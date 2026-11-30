//! The remote-debugging channel (ADR 0122): where a process's socket lives, how messages are
//! framed, and who may connect.
//!
//! On Linux the socket is the abstract Unix socket `@x2-debug-<pid>`: nothing in the file
//! system, gone with the process. On macOS it is the file `/tmp/x2-<uid>/<pid>` in a
//! directory only its user may enter, unlinked at exit.
//!
//! The target creates its socket's descriptor at start-up ([`socket`]) and binds it on the
//! listener thread ([`listen`]); an inspector that finds no socket yet for a process that
//! started moments ago tries again ([`connect`]).

#[cfg(target_os = "macos")]
use std::fs;
use std::io::{self, Read, Write};
#[cfg(target_os = "linux")]
use std::os::linux::net::SocketAddrExt;
#[cfg(target_os = "macos")]
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd, RawFd};
#[cfg(target_os = "linux")]
use std::os::unix::net::SocketAddr;
use std::os::unix::net::UnixStream;
#[cfg(target_os = "macos")]
use std::path::PathBuf;
use std::time::Duration;

/// The first bytes of the hello every target sends on a new connection.
pub(super) const MAGIC: [u8; 4] = *b"X2DB";
/// The protocol version in the hello.
pub(super) const VERSION: u32 = 1;
/// The largest message either side accepts.
const MAX_MESSAGE: usize = 1 << 28;

/// Request: run a script on the main thread (`sys.remote_exec`); the path follows.
pub(super) const EXEC: u8 = b'E';
/// Request: stack traces (`get_stack_trace`); the encoded `StackOptions` follow.
pub(super) const STACK: u8 = b'S';
/// Request: every task's tree (`get_all_awaited_by`); the opcode flag follows.
pub(super) const AWAITED: u8 = b'A';
/// Request: the running tasks' async stacks (`get_async_stack_trace`); the opcode flag
/// follows.
pub(super) const ASYNC_STACK: u8 = b'R';
/// Request: the collection logs (`get_gc_stats`); the `all_interpreters` flag follows.
pub(super) const GC_STATS: u8 = b'G';
/// Request: hold the GIL until `RESUME` (`pause_threads`).
pub(super) const PAUSE: u8 = b'P';
/// Request: release a `PAUSE` (`resume_threads`).
pub(super) const RESUME: u8 = b'U';

/// Reply status: done; the result follows.
pub(super) const OK: u8 = 0;
/// Reply status: failed; a UTF-8 `RuntimeError` message follows.
pub(super) const FAILED: u8 = 1;

/// The real user id of this process.
pub(super) fn own_uid() -> u32 {
    // SAFETY: `getuid` has no preconditions and cannot fail.
    unsafe { libc::getuid() }
}

/// The abstract socket name of process `pid`, `x2-debug-<pid>`.
#[cfg(target_os = "linux")]
fn abstract_name(pid: u32) -> io::Result<SocketAddr> {
    let (name, length) = abstract_bytes(pid);
    SocketAddr::from_abstract_name(&name[..length])
}

/// The bytes of [`abstract_name`] and their count, without allocating.
#[cfg(target_os = "linux")]
fn abstract_bytes(pid: u32) -> ([u8; 19], usize) {
    const PREFIX: &[u8] = b"x2-debug-";
    let mut name = [0_u8; PREFIX.len() + 10];
    name[..PREFIX.len()].copy_from_slice(PREFIX);
    let mut digits = [0_u8; 10];
    let mut count = 0;
    let mut rest = pid;
    loop {
        digits[count] = b'0' + (rest % 10) as u8;
        count += 1;
        rest /= 10;
        if rest == 0 {
            break;
        }
    }
    for (slot, &digit) in name[PREFIX.len()..]
        .iter_mut()
        .zip(digits[..count].iter().rev())
    {
        *slot = digit;
    }
    (name, PREFIX.len() + count)
}

/// A new unbound stream socket for this process's channel, close-on-exec and non-blocking:
/// created at start-up, so its descriptor is taken before Python runs, and bound later by
/// [`listen`].
pub(super) fn socket() -> io::Result<OwnedFd> {
    #[cfg(target_os = "linux")]
    let kind = libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK;
    #[cfg(target_os = "macos")]
    let kind = libc::SOCK_STREAM;
    // SAFETY: `socket` takes scalar arguments.
    let fd = unsafe { libc::socket(libc::AF_UNIX, kind, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the descriptor is new and owned by nothing else.
    let socket = unsafe { OwnedFd::from_raw_fd(fd) };
    #[cfg(target_os = "macos")]
    {
        let on: libc::c_int = 1;
        // SAFETY: `fcntl` and `setsockopt` act on the owned descriptor; `on` outlives the call.
        // `SO_NOSIGPIPE`, which accepted connections inherit, as Rust's sockets set it.
        let set = unsafe {
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) == 0
                && libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) == 0
                && libc::setsockopt(
                    fd,
                    libc::SOL_SOCKET,
                    libc::SO_NOSIGPIPE,
                    (&raw const on).cast(),
                    size_of::<libc::c_int>() as libc::socklen_t,
                ) == 0
        };
        if !set {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(socket)
}

/// Binds `fd` ([`socket`]) to `name` (a file path, or on Linux an abstract name after a NUL)
/// and listens on it.
fn bind_and_listen(fd: RawFd, name: &[u8]) -> io::Result<()> {
    // SAFETY: an all-zero `sockaddr_un` is valid.
    let mut address: libc::sockaddr_un = unsafe { core::mem::zeroed() };
    if name.len() >= address.sun_path.len() {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (slot, &byte) in address.sun_path.iter_mut().zip(name) {
        *slot = byte as libc::c_char;
    }
    // A path is NUL-terminated (the zeroed byte after it); an abstract name is not.
    let terminator = usize::from(name.first() != Some(&0));
    let length = core::mem::offset_of!(libc::sockaddr_un, sun_path) + name.len() + terminator;
    #[cfg(target_os = "macos")]
    {
        address.sun_len = length as u8;
    }
    // SAFETY: `address` is initialised for `length` bytes; `bind` and `listen` act on `fd`.
    let bound = unsafe {
        libc::bind(fd, (&raw const address).cast(), length as libc::socklen_t) == 0
            && libc::listen(fd, 128) == 0
    };
    if bound { Ok(()) } else { Err(io::Error::last_os_error()) }
}

/// Binds this process's socket `fd` ([`socket`]) as process `pid`'s and listens on it.
#[cfg(target_os = "linux")]
pub(super) fn listen(fd: RawFd, pid: u32) -> io::Result<()> {
    let (name, length) = abstract_bytes(pid);
    let mut address = [0_u8; 20];
    address[1..=length].copy_from_slice(&name[..length]);
    bind_and_listen(fd, &address[..=length])
}

/// Connects to the socket of process `pid` once; `NotFound` when it has none.
#[cfg(target_os = "linux")]
fn connect_once(pid: u32) -> io::Result<UnixStream> {
    UnixStream::connect_addr(&abstract_name(pid)?).map_err(|error| {
        if error.kind() == io::ErrorKind::ConnectionRefused {
            io::Error::from(io::ErrorKind::NotFound)
        } else {
            error
        }
    })
}

/// Whether process `pid` ended: it does not exist or is a zombie.
#[cfg(target_os = "linux")]
pub(super) fn gone(pid: u32) -> bool {
    if !process_exists(pid) {
        return true;
    }
    std::fs::read(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
        // `pid (comm) S ...`: the name may hold parentheses, so the state follows the last.
        stat.iter()
            .rposition(|&byte| byte == b')')
            .is_some_and(|close| stat.get(close + 2) == Some(&b'Z'))
    })
}

/// Forgets this process's socket at exit: nothing to do for an abstract socket.
#[cfg(target_os = "linux")]
pub(super) const fn remove(_pid: u32) {}

/// The directory holding the sockets of user `uid`'s processes.
#[cfg(target_os = "macos")]
fn directory(uid: u32) -> PathBuf {
    PathBuf::from(format!("/tmp/x2-{uid}"))
}

/// The socket of process `pid` of user `uid`.
#[cfg(target_os = "macos")]
fn socket_path(uid: u32, pid: u32) -> PathBuf {
    directory(uid).join(pid.to_string())
}

/// Creates the socket directory of this process's user, mode 0700, or checks the one that
/// exists: a directory (not a link) owned by the user that group and others cannot enter.
#[cfg(target_os = "macos")]
fn prepare_directory(uid: u32) -> io::Result<PathBuf> {
    let directory = directory(uid);
    match fs::DirBuilder::new().mode(0o700).create(&directory) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let metadata = fs::symlink_metadata(&directory)?;
    if !metadata.is_dir() || metadata.uid() != uid || metadata.mode() & 0o077 != 0 {
        return Err(io::Error::from(io::ErrorKind::PermissionDenied));
    }
    Ok(directory)
}

/// Where the socket of `pid` is: under the caller's own user first, then under any user's
/// directory the caller can enter (root attaching to another user's process).
#[cfg(target_os = "macos")]
fn locate(pid: u32) -> Option<PathBuf> {
    let own = socket_path(own_uid(), pid);
    if fs::symlink_metadata(&own).is_ok() {
        return Some(own);
    }
    let entries = fs::read_dir("/tmp").ok()?;
    entries
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("x2-"))
        .map(|entry| entry.path().join(pid.to_string()))
        .find(|path| fs::symlink_metadata(path).is_ok())
}

/// Binds this process's socket `fd` ([`socket`]) as process `pid`'s, replacing a file a dead
/// process with this pid left, and listens on it.
#[cfg(target_os = "macos")]
pub(super) fn listen(fd: RawFd, pid: u32) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let uid = own_uid();
    prepare_directory(uid)?;
    let path = socket_path(uid, pid);
    let _removed = fs::remove_file(&path);
    bind_and_listen(fd, path.as_os_str().as_bytes())
}

/// Removes the socket files that processes killed by a signal left in user `uid`'s directory
/// (their pids no longer exist). An inspector does this when it connects: the targets
/// themselves open no directory, which would race the program for descriptors.
#[cfg(target_os = "macos")]
fn prune(uid: u32) {
    let Ok(entries) = fs::read_dir(directory(uid)) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        let dead = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
            .is_some_and(|pid| !process_exists(pid));
        if dead {
            let _removed = fs::remove_file(entry.path());
        }
    }
}

/// Connects to the socket of process `pid` once; `NotFound` when it has none.
#[cfg(target_os = "macos")]
fn connect_once(pid: u32) -> io::Result<UnixStream> {
    let path = locate(pid).ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
    UnixStream::connect(path).map_err(|error| {
        if error.kind() == io::ErrorKind::ConnectionRefused {
            io::Error::from(io::ErrorKind::NotFound)
        } else {
            error
        }
    })
}

/// Whether process `pid` ended: it does not exist or removed its socket at exit.
#[cfg(target_os = "macos")]
pub(super) fn gone(pid: u32) -> bool {
    !process_exists(pid) || locate(pid).is_none()
}

/// Removes this process's socket file at exit.
#[cfg(target_os = "macos")]
pub(super) fn remove(pid: u32) {
    let _removed = fs::remove_file(socket_path(own_uid(), pid));
}

/// How long after its start a process may still be binding its socket: an inspector that
/// finds none for a younger process keeps trying until then.
const BIND_GRACE: Duration = Duration::from_secs(1);

/// Connects to the socket of process `pid`; `NotFound` when it has none. A target binds its
/// socket on its listener thread just after it starts, so a process younger than
/// [`BIND_GRACE`] is retried until it is that old (or gone).
pub(super) fn connect(pid: u32) -> io::Result<UnixStream> {
    #[cfg(target_os = "macos")]
    prune(own_uid());
    let mut delay = Duration::from_millis(1);
    loop {
        match connect_once(pid) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let Some(age) = age(pid).filter(|age| *age < BIND_GRACE) else {
                    return Err(error);
                };
                std::thread::sleep(delay.min(BIND_GRACE - age));
                delay = (delay * 2).min(Duration::from_millis(16));
            }
            result => return result,
        }
    }
}

/// How long ago process `pid` started; `None` when that cannot be read (it does not exist).
#[cfg(target_os = "linux")]
fn age(pid: u32) -> Option<Duration> {
    let stat = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
    // `pid (comm) state ...`: the name may hold parentheses; `starttime` is the 20th field
    // after the name, in clock ticks since boot.
    let close = stat.iter().rposition(|&byte| byte == b')')?;
    let fields = std::str::from_utf8(stat.get(close + 2..)?).ok()?;
    let ticks: u64 = fields.split_ascii_whitespace().nth(19)?.parse().ok()?;
    // SAFETY: `sysconf` takes a scalar argument.
    let per_second = u64::try_from(unsafe { libc::sysconf(libc::_SC_CLK_TCK) }).ok()?.max(1);
    let started = Duration::from_millis(ticks.saturating_mul(1000) / per_second);
    // SAFETY: an all-zero timespec is valid; `clock_gettime` fills it.
    let mut now: libc::timespec = unsafe { core::mem::zeroed() };
    // SAFETY: `now` is writable.
    if unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &raw mut now) } != 0 {
        return None;
    }
    let now = Duration::new(u64::try_from(now.tv_sec).ok()?, u32::try_from(now.tv_nsec).ok()?);
    Some(now.saturating_sub(started))
}

/// How long ago process `pid` started; `None` when that cannot be read (it does not exist).
#[cfg(target_os = "macos")]
fn age(pid: u32) -> Option<Duration> {
    // SAFETY: an all-zero `proc_bsdinfo` is valid.
    let mut info: libc::proc_bsdinfo = unsafe { core::mem::zeroed() };
    let size = libc::c_int::try_from(size_of::<libc::proc_bsdinfo>()).ok()?;
    // SAFETY: `info` is writable for `size` bytes.
    let filled = unsafe {
        libc::proc_pidinfo(
            libc::c_int::try_from(pid).ok()?,
            libc::PROC_PIDTBSDINFO,
            0,
            (&raw mut info).cast(),
            size,
        )
    };
    if filled != size {
        return None;
    }
    let started = std::time::SystemTime::UNIX_EPOCH
        + Duration::new(info.pbi_start_tvsec, u32::try_from(info.pbi_start_tvusec).ok()? * 1000);
    Some(std::time::SystemTime::now().duration_since(started).unwrap_or_default())
}

/// Sends one message: its length, then `payload`.
pub(super) fn send(stream: &mut UnixStream, payload: &[u8]) -> io::Result<()> {
    let length =
        u32::try_from(payload.len()).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    let mut message = Vec::with_capacity(4 + payload.len());
    message.extend_from_slice(&length.to_le_bytes());
    message.extend_from_slice(payload);
    stream.write_all(&message)
}

/// Receives one message ([`send`]).
pub(super) fn receive(stream: &mut UnixStream) -> io::Result<Vec<u8>> {
    let mut length = [0; 4];
    stream.read_exact(&mut length)?;
    let length = u32::from_le_bytes(length) as usize;
    if length > MAX_MESSAGE {
        return Err(io::Error::from(io::ErrorKind::InvalidData));
    }
    let mut payload = vec![0; length];
    stream.read_exact(&mut payload)?;
    Ok(payload)
}

/// The effective user id of the process at the other end of `stream`.
pub(super) fn peer_uid(stream: &UnixStream) -> Option<u32> {
    let fd = stream.as_raw_fd();
    #[cfg(target_os = "linux")]
    {
        let mut credentials = libc::ucred {
            pid: 0,
            uid: 0,
            gid: 0,
        };
        let mut length = size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: `credentials` is writable for `length` bytes, the size `SO_PEERCRED` fills.
        let status = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&raw mut credentials).cast(),
                &raw mut length,
            )
        };
        (status == 0).then_some(credentials.uid)
    }
    #[cfg(target_os = "macos")]
    {
        let (mut uid, mut gid) = (0, 0);
        // SAFETY: both outputs are writable.
        let status = unsafe { libc::getpeereid(fd, &raw mut uid, &raw mut gid) };
        (status == 0).then_some(uid)
    }
}

/// Whether process `pid` exists (`kill(pid, 0)` does not fail with `ESRCH`).
pub(super) fn process_exists(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: signal 0 only checks that the process exists.
    let status = unsafe { libc::kill(pid, 0) };
    status == 0 || io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

/// The file name of process `pid`'s executable, when it can be read.
pub(super) fn executable_name(pid: u32) -> Option<String> {
    #[cfg(target_os = "linux")]
    let path = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
    #[cfg(target_os = "macos")]
    let path = {
        /// `PROC_PIDPATHINFO_MAXSIZE`.
        const MAX_PATH: usize = 4096;
        let mut buffer = vec![0_u8; MAX_PATH];
        // SAFETY: `buffer` is writable for its length.
        let length = unsafe {
            libc::proc_pidpath(
                libc::c_int::try_from(pid).ok()?,
                buffer.as_mut_ptr().cast(),
                MAX_PATH as u32,
            )
        };
        buffer.truncate(usize::try_from(length).ok().filter(|&length| length > 0)?);
        PathBuf::from(String::from_utf8_lossy(&buffer).into_owned())
    };
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
}
