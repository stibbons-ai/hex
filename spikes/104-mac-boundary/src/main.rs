//! Synthetic hex workload for #104: the same source runs natively under launchd + Seatbelt and
//! as a Compose service, so both supervisors confine an identical process.
//!
//! `probe serve CONFIG`  start like a service: validate config, bump persistent boot count, write
//!                       one Document into the Outbox, run the configured probes, then answer
//!                       on the control socket until killed.
//! `probe check CONFIG`  run only the probes (host positive controls).
//! `probe client SOCKET` print the service's control reply; fail unless it is `ok boot=…`.
//! `probe refused SOCKET` succeed only if connecting fails with ECONNREFUSED.
//! `probe kill PID`      SIGKILL a process (distroless images have no `kill`).
//!
//! Probe ops: read, list, open-write, create, rmdir, rename:FROM,TO, link:EXISTING,NEW,
//! symlink:TARGET,NEW, mkfifo:PATH, bind:PATH, swap:A,B (macOS), clone:SRC,DST (macOS), unix,
//! tcp, listen-tcp:ADDR, listen-udp:ADDR (bind, then close at once; no traffic), exec,
//! signal:PID (SIGTERM), pidinfo:PID (macOS; whether `proc_pidinfo` BSD info of
//! the process is returned, nothing of it printed), mach:NAME (macOS bootstrap lookup),
//! launchd-submit:LABEL,FILE (macOS; a user launchd job that runs `touch FILE` once).

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream, ToSocketAddrs, UdpSocket};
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
    #[cfg(target_os = "macos")]
    fn clonefile(from: *const std::ffi::c_char, to: *const std::ffi::c_char, flags: u32) -> i32;
    #[cfg(target_os = "macos")]
    fn proc_pidinfo(pid: i32, flavor: i32, arg: u64, buf: *mut u8, size: i32) -> i32;
    #[cfg(target_os = "macos")]
    static bootstrap_port: u32;
    #[cfg(target_os = "macos")]
    fn bootstrap_look_up(bp: u32, name: *const std::ffi::c_char, sp: *mut u32) -> i32;
}

#[cfg(target_os = "macos")]
mod launchd {
    //! `SMJobSubmit` (ServiceManagement), the API route to a new user launchd job. CF objects are
    //! leaked: the probe exits right after.
    use std::ffi::{CString, c_void};
    type Cf = *const c_void;
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFTypeArrayCallBacks: c_void;
        static kCFTypeDictionaryKeyCallBacks: c_void;
        static kCFTypeDictionaryValueCallBacks: c_void;
        static kCFBooleanTrue: Cf;
        fn CFStringCreateWithCString(a: Cf, s: *const std::ffi::c_char, enc: u32) -> Cf;
        fn CFArrayCreate(a: Cf, v: *const Cf, n: isize, cb: *const c_void) -> Cf;
        fn CFDictionaryCreate(
            a: Cf,
            k: *const Cf,
            v: *const Cf,
            n: isize,
            kcb: *const c_void,
            vcb: *const c_void,
        ) -> Cf;
        fn CFErrorGetCode(e: Cf) -> isize;
    }
    #[link(name = "ServiceManagement", kind = "framework")]
    unsafe extern "C" {
        static kSMDomainUserLaunchd: Cf;
        fn SMJobSubmit(domain: Cf, job: Cf, auth: Cf, err: *mut Cf) -> u8;
    }

    pub fn submit(label: &str, file: &str) -> std::io::Result<()> {
        let s = |v: &str| -> std::io::Result<Cf> {
            let c = CString::new(v).map_err(std::io::Error::other)?;
            Ok(unsafe { CFStringCreateWithCString(std::ptr::null(), c.as_ptr(), 0x0800_0100) })
        };
        unsafe {
            let argv = [s("/usr/bin/touch")?, s(file)?];
            let args = CFArrayCreate(std::ptr::null(), argv.as_ptr(), 2, &kCFTypeArrayCallBacks);
            let keys = [s("Label")?, s("ProgramArguments")?, s("RunAtLoad")?];
            let vals = [s(label)?, args, kCFBooleanTrue];
            let job = CFDictionaryCreate(
                std::ptr::null(),
                keys.as_ptr(),
                vals.as_ptr(),
                3,
                &kCFTypeDictionaryKeyCallBacks,
                &kCFTypeDictionaryValueCallBacks,
            );
            let mut err: Cf = std::ptr::null();
            match SMJobSubmit(kSMDomainUserLaunchd, job, std::ptr::null(), &mut err) {
                0 if err.is_null() => Err(std::io::Error::other("SMJobSubmit false")),
                0 => Err(std::io::Error::other(format!(
                    "SMJobSubmit false code={}",
                    CFErrorGetCode(err)
                ))),
                _ => Ok(()),
            }
        }
    }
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
        ["refused", socket] => refused(socket),
        ["kill", pid] => pid
            .parse()
            .map_err(|_| "bad pid".to_string())
            .and_then(|pid| match unsafe { kill(pid, 9) } {
                0 => Ok(()),
                _ => Err(io::Error::last_os_error().to_string()),
            }),
        _ => {
            eprintln!("usage: probe serve|check CONFIG | client|refused SOCKET | kill PID");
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

/// Each probe prints `name op:target -> ok`, `-> ERR errno=N (Kind)` for an OS error, or
/// `-> ERR <message>` for an error without an errno. ENOENT means the target is absent from
/// this context (e.g. not mounted); EPERM/EACCES means the OS denied it.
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
        // Creates and removes a new file in a directory. A failed removal after a successful
        // create is reported without an errno, so it never reads as a create denial.
        "create" => {
            let p = Path::new(target).join(format!(".probe-{}", std::process::id()));
            File::create_new(&p)?;
            fs::remove_file(&p).map_err(|e| {
                io::Error::other(format!("created {}, cleanup failed: {e}", p.display()))
            })
        }
        "rmdir" => fs::remove_dir(target),
        // `rename:FROM,TO`; `link:EXISTING,NEW` removes the new hard link again on success.
        // `symlink:TARGET,NEW` and `swap:A,B` (atomic exchange) leave their result in place.
        // `clone:SRC,DST` clonefile(2)s SRC (a directory clones its whole tree) and leaves it.
        "rename" | "link" | "symlink" | "swap" | "clone" | "launchd-submit" => {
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
                #[cfg(target_os = "macos")]
                "clone" => {
                    match unsafe { clonefile(c_path(from)?.as_ptr(), c_path(to)?.as_ptr(), 0) } {
                        0 => Ok(()),
                        _ => Err(io::Error::last_os_error()),
                    }
                }
                #[cfg(target_os = "macos")]
                "launchd-submit" => launchd::submit(from, to),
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
        "listen-tcp" => TcpListener::bind(target).map(drop),
        "listen-udp" => UdpSocket::bind(target).map(drop),
        "exec" => Command::new(target).output().map(drop),
        "signal" => {
            let pid = target.parse().map_err(io::Error::other)?;
            match unsafe { kill(pid, 15) } {
                0 => Ok(()),
                _ => Err(io::Error::last_os_error()),
            }
        }
        // Status only: the buffer is discarded. 3 = PROC_PIDTBSDINFO, 136 = its struct size.
        #[cfg(target_os = "macos")]
        "pidinfo" => {
            let pid = target.parse().map_err(io::Error::other)?;
            let mut buf = [0u8; 136];
            match unsafe { proc_pidinfo(pid, 3, 0, buf.as_mut_ptr(), 136) } {
                136 => Ok(()),
                _ => Err(io::Error::last_os_error()),
            }
        }
        // Mach service lookup; 1100 = BOOTSTRAP_NOT_PRIVILEGED (sandbox denial), 1102 = unknown.
        #[cfg(target_os = "macos")]
        "mach" => {
            let mut port = 0;
            match unsafe { bootstrap_look_up(bootstrap_port, c_path(target)?.as_ptr(), &mut port) }
            {
                0 => Ok(()),
                kr => Err(io::Error::other(format!("kern={kr}"))),
            }
        }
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
    valid_reply(&reply)
        .then_some(())
        .ok_or_else(|| format!("not a positive status reply: {reply:?}"))
}

/// The server's only positive reply: `ok boot=N pid=N uid=N\n`.
fn valid_reply(reply: &str) -> bool {
    let Some(fields) = reply.strip_suffix('\n').and_then(|r| r.strip_prefix("ok ")) else {
        return false;
    };
    let mut fields = fields.split(' ');
    ["boot", "pid", "uid"].iter().all(|key| {
        fields
            .next()
            .and_then(|f| f.strip_prefix(key)?.strip_prefix('='))
            .is_some_and(|v| v.parse::<u64>().is_ok())
    }) && fields.next().is_none()
}

/// Connect-stage refusal by error kind (ECONNREFUSED), not message text; a missing socket,
/// any other connect error, or a successful connect fails.
fn refused(socket: &str) -> Result<(), String> {
    match UnixStream::connect(socket) {
        Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => Ok(()),
        Err(e) => Err(format!("connect {socket}: {e} (not refused)")),
        Ok(_) => Err(format!("connect {socket}: connected (not refused)")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A disposable socket path and a server thread that answers one connection with `reply`.
    fn serve_once(name: &str, reply: &'static [u8]) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("probe-test-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s.sock");
        let listener = UnixListener::bind(&path).unwrap();
        std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            s.write_all(reply).ok(); // a refusal test closes without reading
        });
        path
    }

    fn client_on(name: &str, reply: &'static [u8]) -> Result<(), String> {
        let path = serve_once(name, reply);
        let r = client(path.to_str().unwrap());
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
        r
    }

    #[test]
    fn client_accepts_only_positive_status() {
        assert!(client_on("valid", b"ok boot=3 pid=42 uid=501\n").is_ok());
        assert!(client_on("denied", b"denied peer_uid=Some(0)\n").is_err());
        assert!(client_on("denied-none", b"denied peer_uid=None\n").is_err());
        assert!(client_on("empty", b"").is_err());
        for bad in [
            &b"ok\n"[..],
            b"ok boot=3 pid=42 uid=501",
            b"ok boot=x pid=42 uid=501\n",
            b"ok boot=3 pid=42 uid=501 extra=1\n",
            b"okboot=3 pid=42 uid=501\n",
            b"\xff\n",
        ] {
            assert!(!valid_reply(&String::from_utf8_lossy(bad)), "{bad:?}");
        }
    }

    #[test]
    fn refused_only_on_connect_refusal() {
        let dir = std::env::temp_dir().join(format!("probe-test-{}-refused", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        // A socket file with no listener behind it: connect is refused.
        let stale = dir.join("stale.sock");
        drop(UnixListener::bind(&stale).unwrap());
        assert!(refused(stale.to_str().unwrap()).is_ok());
        assert!(refused(dir.join("missing.sock").to_str().unwrap()).is_err());
        fs::remove_dir_all(&dir).unwrap();

        // Accepted, then denied / empty (read-stage or protocol failure), and a valid server.
        for (name, reply) in [
            ("r-denied", &b"denied peer_uid=None\n"[..]),
            ("r-empty", b""),
            ("r-valid", b"ok boot=1 pid=1 uid=1\n"),
        ] {
            let path = serve_once(name, reply);
            assert!(refused(path.to_str().unwrap()).is_err(), "{name}");
            fs::remove_dir_all(path.parent().unwrap()).unwrap();
        }
    }
}
