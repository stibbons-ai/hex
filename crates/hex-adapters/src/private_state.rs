//! Private state paths shared by SQLite adapters.

use std::fs::{self, OpenOptions};
use std::io::ErrorKind;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use hex_application::{LedgerError, StorageCause};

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
    // SQLite opens the file, and its journal, by name: use a name only this account or
    // root can redirect, without symlinks, below directories no other account may change.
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
    state_file(&path, owner)?;
    Ok(path)
}

fn state_file(path: &Path, owner: u32) -> Result<(), LedgerError> {
    static CREATE: Mutex<()> = Mutex::new(());
    // Serialize create through close: closing any descriptor can drop this process's SQLite locks.
    let _guard = CREATE.lock().unwrap_or_else(PoisonError::into_inner);
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
    {
        Ok(file) => {
            drop(file);
            Ok(())
        }
        Err(error)
            if error.kind() == ErrorKind::AlreadyExists
                && fs::symlink_metadata(path).is_ok_and(|meta| {
                    meta.is_file() && meta.uid() == owner && meta.mode() & 0o200 != 0
                }) =>
        {
            Ok(())
        }
        _ => Err(LedgerError::Storage {
            during: "use the state file (it must be a regular file that you own and can write)",
            cause: StorageCause::CannotOpen,
        }),
    }
}

/// Whether no account but `owner` and root can rename or replace any directory above the
/// absolute, symlink-free `dir`: each belongs to one of them and is writable by no one else,
/// or is sticky (like /tmp), where others cannot rename or remove what is not theirs.
fn trusted_above(dir: &Path, owner: u32) -> bool {
    dir.ancestors().skip(1).all(|ancestor| {
        fs::symlink_metadata(ancestor).is_ok_and(|meta| {
            (meta.uid() == owner || meta.uid() == 0)
                && (meta.mode() & 0o022 == 0 || meta.mode() & 0o1000 != 0)
        })
    })
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use crate::control::euid;

    use super::*;

    #[test]
    fn an_existing_private_state_file_must_belong_to_the_expected_owner() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.sqlite");
        fs::write(&path, b"").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();

        state_file(&path, euid()).unwrap();
        assert!(matches!(
            state_file(&path, euid().wrapping_add(1)),
            Err(LedgerError::Storage {
                during: "use the state file (it must be a regular file that you own and can write)",
                cause: StorageCause::CannotOpen,
            })
        ));
    }

    #[test]
    fn only_directories_of_this_account_or_root_are_trusted_above_the_state() {
        let dir = tempfile::tempdir().unwrap();
        let state = fs::canonicalize(dir.path()).unwrap().join("state");
        fs::create_dir(&state).unwrap();
        assert!(trusted_above(&state, euid()));
        // The temporary directory above `state` belongs to this account, not to that one.
        assert!(!trusted_above(&state, euid().wrapping_add(1)));
    }
}
