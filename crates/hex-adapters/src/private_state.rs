use std::fs::{self, OpenOptions};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use hex_application::{LedgerError, StorageCause};

/// SQLite opens the file and its journal by name. Use a private, canonical directory
/// that only this account or root can redirect, and create the file before SQLite sees it.
pub(crate) fn private_file(dir: &Path, file: &str, owner: u32) -> Result<PathBuf, LedgerError> {
    let private = |cause| LedgerError::Storage {
        during: "use the state directory (it must be yours, mode 700)",
        cause,
    };
    let is_private = |dir: &Path| {
        let meta = fs::symlink_metadata(dir).map_err(|_| private(StorageCause::CannotOpen))?;
        if !meta.is_dir() || meta.uid() != owner || meta.mode() & 0o077 != 0 {
            return Err(private(StorageCause::PermissionDenied));
        }
        Ok(())
    };
    is_private(dir)?;
    let dir = fs::canonicalize(dir).map_err(|_| private(StorageCause::CannotOpen))?;
    is_private(&dir)?;
    if !trusted_above(&dir, owner) {
        return Err(LedgerError::Storage {
            during: "use the state directory (every directory above it must be yours or \
                     root's and writable by no one else, unless sticky like /tmp)",
            cause: StorageCause::PermissionDenied,
        });
    }
    let path = dir.join(file);
    let handle = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
        .map_err(|_| private(StorageCause::CannotOpen))?;
    if !handle.metadata().is_ok_and(|meta| meta.is_file()) {
        return Err(private(StorageCause::CannotOpen));
    }
    Ok(path)
}

/// Sticky directories (like /tmp) also prevent other accounts replacing entries they don't own.
pub(crate) fn trusted_above(dir: &Path, owner: u32) -> bool {
    dir.ancestors().skip(1).all(|ancestor| {
        fs::symlink_metadata(ancestor).is_ok_and(|meta| {
            (meta.uid() == owner || meta.uid() == 0)
                && (meta.mode() & 0o022 == 0 || meta.mode() & 0o1000 != 0)
        })
    })
}
