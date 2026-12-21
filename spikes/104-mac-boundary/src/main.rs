//! Synthetic hex workload for #104: the same source runs natively under launchd + Seatbelt and
//! as a Compose service, so both supervisors confine an identical process.
//!
//! `probe serve CONFIG`  start like a service: validate config, bump persistent boot count, write
//!                       one Document into the Outbox, run the configured probes, then answer
//!                       on the control socket until killed.
//! `probe check CONFIG`  run only the probes (host positive controls).
//! `probe client SOCKET` print the service's control reply.
//! `probe kill PID`      SIGKILL a process (distroless images have no `kill`).
//!
//! Probe ops: read, list, open-write, create, rmdir, rename:FROM,TO, link:EXISTING,NEW,
//! symlink:TARGET,NEW, mkfifo:PATH, bind:PATH, swap:A,B (macOS), unix, tcp, exec.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::Duration;

unsafe extern "C" {
    #[cfg(target_os = "macos")]
    fn getpeereid(fd: i32, uid: *mut u32, gid: *mut u32) -> i32;
    #[cfg(target_os = "linux")]
    fn getsockopt(fd: i32, level: i32, name: i32, val: *mut [u32; 3], len: *mut u32) -> i32;
    fn geteuid() -> u32;
    fn kill(pid: i32, sig: i32) -> i32;
    #[cfg(target_os = "macos")]
    fn mkfifo(path: *const std::ffi::c_char, mode: u16) -> i32;
    #[cfg(target_os = "linux")]
    fn mkfifo(path: *const std::ffi::c_char, mode: u32) -> i32;
    #[cfg(target_os = "macos")]
    fn renamex_np(from: *const std::ffi::c_char, to: *const std::ffi::c_char, flags: u32) -> i32;
}

fn c_path(p: &str) -> io::Result<std::ffi::CString> {
    std::ffi::CString::new(p).map_err(io::Error::other)
}

/// The connecting peer's effective uid, as the kernel reports it.
fn peer_uid(fd: i32) -> Option<u32> {
    #[cfg(target_os = "macos")]
    {
        let (mut uid, mut gid) = (0, 0);
        (unsafe { getpeereid(fd, &mut uid, &mut gid) } == 0).then_some(uid)
    }
    #[cfg(target_os = "linux")]
    {
        // SOL_SOCKET=1, SO_PEERCRED=17; struct ucred { pid, uid, gid }.
        let (mut cred, mut len) = ([0u32; 3], 12u32);
        (unsafe { getsockopt(fd, 1, 17, &mut cred, &mut len) } == 0).then_some(cred[1])
    }
}

struct Config {
    state: PathBuf,
    outbox: PathBuf,
    socket: PathBuf,
    probes: Vec<(String, String)>,
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["serve", config] => load(config).and_then(|c| serve(&c)),
        ["check", config] => load(config).map(|c| run_probes(&c.probes, &mut io::stdout())),
        ["client", socket] => client(socket),
        ["kill", pid] => pid
            .parse()
            .map_err(|_| "bad pid".to_string())
            .and_then(|pid| match unsafe { kill(pid, 9) } {
                0 => Ok(()),
                _ => Err(io::Error::last_os_error().to_string()),
            }),
        _ => {
            eprintln!("usage: probe serve|check CONFIG | client SOCKET | kill PID");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("probe: {e}");
            ExitCode::FAILURE
        }
    }
}

/// `key=value` lines; `probe.<name>=<op>:<target>`. Unknown keys fail startup (the bad-config
/// case), so a supervisor sees a deterministic startup failure.
fn load(path: &str) -> Result<Config, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("bad config: read {path}: {e}"))?;
    let (mut state, mut outbox, mut socket, mut probes) = (None, None, None, Vec::new());
    for line in text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
    {
        let (key, value) = line.split_once('=').ok_or("bad config: line without =")?;
        match key {
            "state" => state = Some(PathBuf::from(value)),
            "outbox" => outbox = Some(PathBuf::from(value)),
            "socket" => socket = Some(PathBuf::from(value)),
            _ => match key.strip_prefix("probe.") {
                Some(name) => probes.push((name.to_string(), value.to_string())),
                None => return Err("bad config: unknown key".into()),
            },
        }
    }
    let need = |v: Option<PathBuf>, k: &str| v.ok_or(format!("bad config: missing {k}"));
    Ok(Config {
        state: need(state, "state")?,
        outbox: need(outbox, "outbox")?,
        socket: need(socket, "socket")?,
        probes,
    })
}

fn serve(c: &Config) -> Result<(), String> {
    let boot = bump_boot(&c.state).map_err(|e| format!("state: {e}"))?;
    let pid = std::process::id();
    let uid = unsafe { geteuid() };
    println!("start boot={boot} pid={pid} uid={uid}");

    // Outbox handoff: write via `.partial` (hex-sync skips it), then rename into place.
    let doc = format!("%PDF-1.4\n% synthetic Document boot={boot} pid={pid}\n");
    let dir = c.outbox.join("2026-12/ER");
    let name = format!("probe-boot-{boot}.pdf");
    write_atomic(&dir, &name, doc.as_bytes()).map_err(|e| format!("outbox: {e}"))?;
    write_atomic(&c.state, &format!("doc-{boot}.bytes"), doc.as_bytes())
        .map_err(|e| format!("state: {e}"))?;

    let mut report = Vec::new();
    run_probes(&c.probes, &mut report);
    write_atomic(&c.state, &format!("probes-{boot}.txt"), &report)
        .map_err(|e| format!("state: {e}"))?;
    io::stdout().write_all(&report).ok();

    // Control socket: a leftover socket from a killed run is replaced (spike only).
    match fs::remove_file(&c.socket) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(format!("socket: {e}")),
        _ => {}
    }
    let listener = UnixListener::bind(&c.socket).map_err(|e| format!("socket: {e}"))?;
    println!("ready boot={boot}");
    for stream in listener.incoming() {
        let Ok(mut s) = stream else { continue };
        let reply = match peer_uid(s.as_raw_fd()) {
            Some(peer) if peer == uid => format!("ok boot={boot} pid={pid} uid={uid}\n"),
            peer => format!("denied peer_uid={peer:?}\n"),
        };
        s.write_all(reply.as_bytes()).ok();
    }
    Ok(())
}

fn bump_boot(state: &Path) -> io::Result<u64> {
    let boot = match fs::read_to_string(state.join("boot")) {
        Ok(s) => s.trim().parse::<u64>().map_err(io::Error::other)? + 1,
        Err(e) if e.kind() == io::ErrorKind::NotFound => 1,
        Err(e) => return Err(e),
    };
    write_atomic(state, "boot", boot.to_string().as_bytes())?;
    Ok(boot)
}

fn write_atomic(dir: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let tmp = dir.join(format!("{name}.partial"));
    let mut f = File::create(&tmp)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    fs::rename(&tmp, dir.join(name))?;
    File::open(dir)?.sync_all()
}

/// Each probe prints `name op target -> ok` or `-> ERR errno=N`. ENOENT means the target is
/// absent from this context (e.g. not mounted); EPERM/EACCES means the OS denied it.
fn run_probes(probes: &[(String, String)], out: &mut impl Write) {
    for (name, spec) in probes {
        let (op, target) = spec.split_once(':').unwrap_or((spec, ""));
        let result = probe(op, target);
        let verdict = match &result {
            Ok(()) => "ok".to_string(),
            Err(e) => match e.raw_os_error() {
                Some(n) => format!("ERR errno={n} ({:?})", e.kind()),
                None => format!("ERR {e}"),
            },
        };
        writeln!(out, "{name} {op}:{target} -> {verdict}").ok();
    }
}

fn probe(op: &str, target: &str) -> io::Result<()> {
    match op {
        "read" => fs::read(target).map(drop),
        "list" => fs::read_dir(target).map(drop),
        // Opens an existing file for writing without changing it.
        "open-write" => OpenOptions::new().write(true).open(target).map(drop),
        // Creates and removes a new file in a directory.
        "create" => {
            let p = Path::new(target).join(format!(".probe-{}", std::process::id()));
            File::create_new(&p)?;
            fs::remove_file(p)
        }
        "rmdir" => fs::remove_dir(target),
        // `rename:FROM,TO`; `link:EXISTING,NEW` removes the new hard link again on success.
        // `symlink:TARGET,NEW` and `swap:A,B` (atomic exchange) leave their result in place.
        "rename" | "link" | "symlink" | "swap" => {
            let (from, to) = target
                .split_once(',')
                .ok_or_else(|| io::Error::other("want FROM,TO"))?;
            match op {
                "rename" => fs::rename(from, to),
                "symlink" => std::os::unix::fs::symlink(from, to),
                #[cfg(target_os = "macos")]
                "swap" => {
                    match unsafe { renamex_np(c_path(from)?.as_ptr(), c_path(to)?.as_ptr(), 2) } {
                        0 => Ok(()), // 2 = RENAME_SWAP
                        _ => Err(io::Error::last_os_error()),
                    }
                }
                "link" => fs::hard_link(from, to).and_then(|()| fs::remove_file(to)),
                _ => Err(io::Error::other("unsupported op")),
            }
        }
        // Leave the FIFO or socket file in place.
        "mkfifo" => match unsafe { mkfifo(c_path(target)?.as_ptr(), 0o600) } {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        },
        "bind" => UnixListener::bind(target).map(drop),
        "unix" => UnixStream::connect(target).map(drop),
        // Tries every resolved address, like a real client: under Seatbelt the resolver
        // lists IPv6 first even when the host has no IPv6 route.
        "tcp" => {
            let mut last = io::Error::from(io::ErrorKind::NotFound);
            for addr in target.to_socket_addrs()? {
                match TcpStream::connect_timeout(&addr, Duration::from_secs(2)) {
                    Ok(_) => return Ok(()),
                    Err(e) => last = e,
                }
            }
            Err(last)
        }
        "exec" => Command::new(target).output().map(drop),
        _ => Err(io::Error::other("unknown probe op")),
    }
}

fn client(socket: &str) -> Result<(), String> {
    let mut s = UnixStream::connect(socket).map_err(|e| format!("connect {socket}: {e}"))?;
    s.set_read_timeout(Some(Duration::from_secs(3))).ok();
    let mut reply = String::new();
    s.read_to_string(&mut reply)
        .map_err(|e| format!("read: {e}"))?;
    print!("{reply}");
    Ok(())
}
