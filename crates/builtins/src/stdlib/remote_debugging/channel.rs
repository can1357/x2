//! The remote-debugging channel (ADR 0122): where a process's socket lives, how messages are
//! framed, and who may connect.
//!
//! On Linux the socket is the abstract Unix socket `@x2-debug-<pid>`: nothing in the file
//! system, gone with the process. On macOS it is the file `/tmp/x2-<uid>/<pid>` in a
//! directory only its user may enter, unlinked at exit.

#[cfg(target_os = "macos")]
use std::fs;
use std::io::{self, Read, Write};
#[cfg(target_os = "linux")]
use std::os::linux::net::SocketAddrExt;
#[cfg(target_os = "macos")]
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::os::unix::io::AsRawFd;
#[cfg(target_os = "linux")]
use std::os::unix::net::SocketAddr;
use std::os::unix::net::{UnixListener, UnixStream};
#[cfg(target_os = "macos")]
use std::path::PathBuf;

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
///
/// Built without allocating: the listener thread's first allocation would make glibc map a
/// malloc arena for it, a cost every process would pay at start-up.
#[cfg(target_os = "linux")]
fn abstract_name(pid: u32) -> io::Result<SocketAddr> {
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
    SocketAddr::from_abstract_name(&name[..PREFIX.len() + count])
}

/// Binds the socket of this process, `pid`.
#[cfg(target_os = "linux")]
pub(super) fn listen(pid: u32) -> io::Result<UnixListener> {
    UnixListener::bind_addr(&abstract_name(pid)?)
}

/// Connects to the socket of process `pid`; `NotFound` when it has none.
#[cfg(target_os = "linux")]
pub(super) fn connect(pid: u32) -> io::Result<UnixStream> {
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

/// Binds the socket of this process, `pid`, replacing a file a dead process with this pid
/// left.
#[cfg(target_os = "macos")]
pub(super) fn listen(pid: u32) -> io::Result<UnixListener> {
    let uid = own_uid();
    prepare_directory(uid)?;
    let path = socket_path(uid, pid);
    let _removed = fs::remove_file(&path);
    let listener = UnixListener::bind(path)?;
    prune(uid);
    Ok(listener)
}

/// Removes the socket files that processes killed by a signal left in user `uid`'s directory
/// (their pids no longer exist).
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

/// Connects to the socket of process `pid`; `NotFound` when it has none.
#[cfg(target_os = "macos")]
pub(super) fn connect(pid: u32) -> io::Result<UnixStream> {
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
