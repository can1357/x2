//! `internal:net`: the socket natives behind `node:net` (`node::net`), `node:dns`, `node:http`
//! and `Bun.serve` (`lib/ts/node/{dns,http}.ts`, `lib/ts/internal/bun/serve.ts`), on the host's
//! libuv loop (ADR 0202).
//!
//! A socket is a libuv stream — `uv_tcp_t` for TCP, `uv_pipe_t` for Unix-domain sockets and
//! Windows named pipes — created on the calling thread's loop and driven by libuv itself:
//! `uv_read_start`/`uv_write`/`uv_shutdown`, `uv_listen`/`uv_accept`,
//! `uv_tcp_connect`/`uv_pipe_connect`, `uv_close`. libuv's callbacks queue an [`Event`] for the
//! owner's next [`dispatch`], which runs the stream callbacks of `node::net`. `node::net` also
//! calls the socket functions here directly; failures come back as negative errnos for it to
//! turn into Node's errors. The JS functions:
//!
//! | Function | Result |
//! |---|---|
//! | `listen(address, port, backlog, ipv6Only)` | a token for a bound listening TCP socket |
//! | `listenUnix(path, backlog)` | a token for a bound listening Unix-domain socket / pipe |
//! | `lookup(host, family, flags, callback)` | asynchronously delivers `[[address, family], …]` in resolver order or a negative libuv status |
//! | `lookupSync(host, family, flags)` | the synchronous form for `Bun.serve`'s immediate bind |
//! | `aiFlags()` | `[AI_ADDRCONFIG, AI_V4MAPPED, AI_ALL]` |
//!
//! A `listen` token is adopted by the server that passes it to `_listen2` ([`take_bound`]).
//! `lookup` submits misses to libuv's resolver pool; only the owner loop touches JS values.
//! A miss whose key already has a request in flight on the same loop waits for that request
//! instead of submitting another (a burst of connects to one host resolves it once).

use core::cell::Cell;
use core::ffi::{c_char, c_int};
use core::mem;
use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::ffi::{CStr, CString};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use libuv_sys2 as uv;

use abi::Value;
use objects::list;
use objects::{Gc, MethodDef, NativeSig, PyResult, Rt, SigArg};
use objects::string::Str;

use super::event_loop::{Loop, free_record, new_record};
use super::spawn_native::{V2, V3, errno, int_arg, module, positional, string_arg, value_entry, value_sig};
use super::{arg, int_value, new_str, rust_text, type_error, vm_of};
use crate::VmThread;
use crate::registry::StateKey;

static NET_MODULE: StateKey = StateKey::new("js.internal_net");

const V4: &[SigArg] = &[SigArg::Value; 4];
const PIPE_NO_TRUNCATE: u32 = 1;

// ---------------------------------------------------------------------------------------
// Sockets.
// ---------------------------------------------------------------------------------------

/// Whether a stream is a TCP socket (`uv_tcp_t`) or a Unix-domain socket / Windows named pipe
/// (`uv_pipe_t`).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    /// A `uv_tcp_t`.
    Tcp,
    /// A `uv_pipe_t`.
    Pipe,
}

/// A libuv stream (ADR 0202): a `uv_tcp_t` or `uv_pipe_t` in `handle`, interpreted by `kind`,
/// with the id of the JS handle it serves while its events wait for the owner's next
/// [`dispatch`]. The libuv record is the first field, so the pointer libuv hands a callback
/// *is* this record; `data` points back here for the callbacks that only receive a
/// `uv_stream_t`.
#[repr(C)]
pub(super) struct Socket {
    handle: uv::uv_pipe_t,
    kind: Cell<Kind>,
    id: Cell<u64>,
    event_loop: *mut uv::uv_loop_t,
    /// The buffer an `onread` socket reads into (null: the pooled slab), and its length.
    dest: Cell<*mut u8>,
    dest_len: Cell<usize>,
    write_poll: Cell<*mut WritePoll>,
}

/// A readiness event a libuv callback queued for the owner thread's next dispatch.
pub(super) enum Event {
    /// Bytes read (`uv_read_cb` with a positive count).
    Read(Vec<u8>),
    /// The peer ended its side of the stream (`UV_EOF`).
    Eof,
    /// The read failed with this errno.
    ReadError(c_int),
    /// A write completed: how many bytes the kernel took and `0` or an errno.
    Written { written: usize, status: c_int },
    /// A socket that had a short, unbuffered write is writable again.
    Writable(c_int),
    /// A connect settled: `0` or an errno.
    Connected(c_int),
    /// A listener's accept: the client stream and `0` or an errno (`client` then null).
    Accepted { client: *mut Socket, status: c_int },
    /// A shutdown completed: `0` or an errno.
    ShutDown(c_int),
}

/// Owner-thread notifications, in the order libuv delivered them.
enum Report {
    Socket { id: u64, event: Event },
    Lookup { id: u64, result: LookupResult, direct: bool },
}

/// A listening socket `internal:net`'s `listen`/`listenUnix` bound, held until the server
/// adopts it (the token it returned is passed to `_listen2`).
pub(super) struct Bound {
    /// The bound, listening stream.
    pub sock: *mut Socket,
    /// A Unix-domain socket / Windows named pipe.
    pub pipe: bool,
    /// The path a pipe bound, removed on close as libuv does.
    pub path: Option<String>,
}

thread_local! {
    /// The events libuv's callbacks queued during the loop turn, run by the owner's next
    /// dispatch. Owner thread only.
    static SINK: RefCell<VecDeque<Report>> = RefCell::new(VecDeque::new());
    /// Reused fixed-size read buffers for `uv_read_start`'s alloc callback.
    static READ_BUFFERS: RefCell<Vec<Box<[u8]>>> = RefCell::new(Vec::new());
    /// Listening sockets awaiting adoption by a server.
    static BOUND: RefCell<HashMap<u64, Bound>> = RefCell::new(HashMap::new());
    /// Next owner-thread id for a bound listener or pending lookup.
    static NEXT_TOKEN: Cell<u64> = const { Cell::new(1 << 40) };
    /// The resolver requests in flight: their loop, key, id and the ids of the later
    /// identical lookups that wait for their answer.
    static IN_FLIGHT: RefCell<Vec<InFlight>> = const { RefCell::new(Vec::new()) };
}

/// The size of one read buffer.
const READ_SIZE: usize = 65536;

/// The kind of `sock`.
pub(super) fn kind_of(sock: *mut Socket) -> Kind {
    // SAFETY: a live record.
    unsafe { (*sock).kind.get() }
}

/// Gives a bound listening socket to its adopting server, or `None` for an unknown token.
pub(super) fn take_bound(token: u64) -> Option<Bound> {
    BOUND.with(|bound| bound.borrow_mut().remove(&token))
}

/// The libuv stream pointer of `sock`.
fn stream(sock: *mut Socket) -> *mut uv::uv_stream_t {
    // SAFETY: a live record whose handle is its first field.
    unsafe { (&raw mut (*sock).handle).cast::<uv::uv_stream_t>() }
}

/// The libuv handle pointer of `sock`.
fn handle(sock: *mut Socket) -> *mut uv::uv_handle_t {
    // SAFETY: a live record whose handle is its first field.
    unsafe { (&raw mut (*sock).handle).cast::<uv::uv_handle_t>() }
}

/// A libuv stream of `kind` on `event_loop`: the record, or an errno.
fn new_socket(event_loop: *mut uv::uv_loop_t, kind: Kind) -> Result<*mut Socket, c_int> {
    // SAFETY: an all-zero record is the state every `uv_*_init` starts from.
    let sock = Box::into_raw(Box::new(Socket {
        handle: unsafe { mem::zeroed() },
        kind: Cell::new(kind),
        id: Cell::new(0),
        event_loop,
        dest: Cell::new(core::ptr::null_mut()),
        dest_len: Cell::new(0),
        write_poll: Cell::new(core::ptr::null_mut()),
    }));
    // SAFETY: a fresh heap record that never moves.
    let status = unsafe {
        match kind {
            Kind::Tcp => uv::uv_tcp_init(event_loop, (&raw mut (*sock).handle).cast::<uv::uv_tcp_t>()),
            Kind::Pipe => uv::uv_pipe_init(event_loop, &raw mut (*sock).handle, 0),
        }
    };
    if status < 0 {
        // SAFETY: the record above, freed once (libuv did not take it).
        drop(unsafe { Box::from_raw(sock) });
        return Err(status);
    }
    // SAFETY: a live record; the callbacks that only get the stream pointer find it here.
    unsafe { (*sock).handle.data = sock.cast() };
    Ok(sock)
}

/// A fresh TCP stream on `event_loop`.
pub(super) fn tcp(event_loop: Loop) -> Result<*mut Socket, c_int> {
    new_socket(event_loop.as_ptr(), Kind::Tcp)
}

/// A fresh Unix-domain socket / Windows named-pipe stream on `event_loop`.
pub(super) fn pipe(event_loop: Loop) -> Result<*mut Socket, c_int> {
    new_socket(event_loop.as_ptr(), Kind::Pipe)
}

/// Adopts `fd` (a socket, or a Unix-domain socket for `pipe`): the stream, or an errno. libuv
/// takes ownership of the descriptor on success.
pub(super) fn adopt_fd(event_loop: Loop, fd: c_int, pipe: bool) -> Result<*mut Socket, c_int> {
    let kind = if pipe { Kind::Pipe } else { Kind::Tcp };
    let sock = new_socket(event_loop.as_ptr(), kind)?;
    // SAFETY: a live record; the descriptor's type matches the platform's socket descriptor.
    let status = unsafe {
        if pipe {
            uv::uv_pipe_open(&raw mut (*sock).handle, fd as uv::uv_file)
        } else {
            uv::uv_tcp_open((&raw mut (*sock).handle).cast::<uv::uv_tcp_t>(), fd as uv::uv_os_sock_t)
        }
    };
    if status < 0 {
        // SAFETY: the record above, closed once (the descriptor stays the caller's).
        unsafe { uv::uv_close(handle(sock), Some(free_record::<Socket>)) };
        return Err(status);
    }
    Ok(sock)
}

/// Binds `sock` to the numeric address `ip:port` (`uv_tcp_bind`, `UV_TCP_IPV6ONLY` and
/// `UV_TCP_REUSEPORT` as asked): 0 or an errno.
pub(super) fn bind_tcp(sock: *mut Socket, ip: &str, port: u16, ipv6_only: bool, reuse_port: bool) -> c_int {
    let Some(text) = CString::new(ip).ok() else { return -libc::EINVAL };
    // SAFETY: an all-zero storage is a valid address buffer for either family.
    let mut storage: uv::sockaddr_storage = unsafe { mem::zeroed() };
    // SAFETY: a live string and storage buffer; the helpers fill one address.
    let filled = unsafe {
        if ip.contains(':') {
            uv::uv_ip6_addr(text.as_ptr(), c_int::from(port), (&raw mut storage).cast::<uv::sockaddr_in6>())
        } else {
            uv::uv_ip4_addr(text.as_ptr(), c_int::from(port), (&raw mut storage).cast::<uv::sockaddr_in>())
        }
    };
    if filled < 0 {
        return filled;
    }
    let mut flags = 0;
    if ipv6_only {
        flags |= uv::uv_tcp_flags_UV_TCP_IPV6ONLY;
    }
    if reuse_port {
        flags |= uv::uv_tcp_flags_UV_TCP_REUSEPORT;
    }
    // SAFETY: a live record and a filled address.
    let status = unsafe { uv::uv_tcp_bind((&raw mut (*sock).handle).cast::<uv::uv_tcp_t>(), (&raw const storage).cast::<uv::sockaddr>(), flags) };
    status
}

/// Binds the pipe `sock` to `path`: 0 or an errno.
pub(super) fn bind_pipe(sock: *mut Socket, path: &str) -> c_int {
    if path.as_bytes().get(1..).is_some_and(|tail| tail.contains(&0)) {
        return -libc::EINVAL;
    }
    // SAFETY: a live record and the explicit path byte range, also for Linux abstract paths.
    unsafe { uv::uv_pipe_bind2(&raw mut (*sock).handle, path.as_ptr().cast(), path.len(), PIPE_NO_TRUNCATE) }
}

/// Starts accepting connections on the bound `sock`: 0 or an errno.
pub(super) fn listen(sock: *mut Socket, backlog: c_int) -> c_int {
    // SAFETY: a live, bound record.
    let status = unsafe { uv::uv_listen(stream(sock), backlog, Some(on_connection)) };
    status
}

/// Starts connecting the TCP `sock` to `ip:port`; its settlement arrives as
/// [`Event::Connected`]. 0 or an errno.
pub(super) fn connect_tcp(sock: *mut Socket, ip: &str, port: u16) -> c_int {
    let Some(text) = CString::new(ip).ok() else { return -libc::EINVAL };
    // SAFETY: an all-zero storage is a valid address buffer.
    let mut storage: uv::sockaddr_storage = unsafe { mem::zeroed() };
    // SAFETY: a live string and storage buffer.
    let filled = unsafe {
        if ip.contains(':') {
            uv::uv_ip6_addr(text.as_ptr(), c_int::from(port), (&raw mut storage).cast::<uv::sockaddr_in6>())
        } else {
            uv::uv_ip4_addr(text.as_ptr(), c_int::from(port), (&raw mut storage).cast::<uv::sockaddr_in>())
        }
    };
    if filled < 0 {
        return filled;
    }
    let req = new_record::<uv::uv_connect_t>();
    // SAFETY: libuv finishes this request before freeing its stream.
    unsafe { (*req).data = sock.cast() };
    // SAFETY: a live record, address and request; on success libuv owns `req` until `on_connect`.
    let status = unsafe { uv::uv_tcp_connect(req, (&raw mut (*sock).handle).cast::<uv::uv_tcp_t>(), (&raw const storage).cast::<uv::sockaddr>(), Some(on_connect)) };
    if status < 0 {
        // SAFETY: libuv refused the request; no callback owns it.
        unsafe { drop(Box::from_raw(req)) };
        return status;
    }
    0
}

/// Starts connecting the pipe `sock` to `path`; its settlement arrives as
/// [`Event::Connected`]. 0 or an errno.
pub(super) fn connect_pipe(sock: *mut Socket, path: &str) -> c_int {
    if path.as_bytes().get(1..).is_some_and(|tail| tail.contains(&0)) {
        return -libc::EINVAL;
    }
    let req = new_record::<uv::uv_connect_t>();
    // SAFETY: a live record, request and explicit path byte range. libuv finishes an
    // accepted request before freeing the stream.
    let status = unsafe {
        (*req).data = sock.cast();
        uv::uv_pipe_connect2(req, &raw mut (*sock).handle, path.as_ptr().cast(), path.len(), PIPE_NO_TRUNCATE, Some(on_connect))
    };
    if status < 0 {
        // SAFETY: no callback runs for a rejected request.
        unsafe { drop(Box::from_raw(req)) };
    }
    status
}

/// Names the JS handle (its registry id) that `sock`'s events are reported to.
pub(super) fn set_id(sock: *mut Socket, id: u64) {
    // SAFETY: a live record.
    unsafe { (*sock).id.set(id) };
}

/// Starts reading on `sock` (`uv_read_start`). `dest` (with its byte length) is the `onread`
/// buffer to read into, or null for a pooled slab.
pub(super) fn read_start(sock: *mut Socket, dest: *mut u8, dest_len: usize) -> c_int {
    // SAFETY: a live record.
    unsafe {
        (*sock).dest.set(dest);
        (*sock).dest_len.set(dest_len);
    }
    // SAFETY: a live, connected record.
    let status = unsafe { uv::uv_read_start(stream(sock), Some(on_alloc), Some(on_read)) };
    status
}

/// Stops reading on `sock`.
pub(super) fn read_stop(sock: *mut Socket) {
    // SAFETY: a live record.
    unsafe { uv::uv_read_stop(stream(sock)) };
}

/// A one-shot writable watch for an unbuffered write. On Unix libuv needs a
/// distinct descriptor because the stream already owns the original fd's watcher.
#[repr(C)]
struct WritePoll {
    handle: uv::uv_poll_t,
    socket: *mut Socket,
    #[cfg(unix)]
    _fd: std::os::fd::OwnedFd,
}

unsafe extern "C" fn direct_writable(poll: *mut uv::uv_poll_t, status: c_int, _: c_int) {
    // SAFETY: the socket owns this watch until either side closes it.
    let sock = unsafe { (*poll.cast::<WritePoll>()).socket };
    stop_write_poll(sock);
    push_event(sock, Event::Writable(status));
}

fn stop_write_poll(sock: *mut Socket) {
    // SAFETY: a live socket; the watch is cleared before it can close or report again.
    let poll = unsafe { (*sock).write_poll.replace(core::ptr::null_mut()) };
    if !poll.is_null() {
        // SAFETY: an initialized watch; closing stops it and releases the borrowed fd
        // before the close callback drops its owned copy.
        unsafe { uv::uv_close(poll.cast(), Some(free_record::<WritePoll>)) };
    }
}

fn start_write_poll(sock: *mut Socket) -> c_int {
    // SAFETY: a live socket on the calling thread.
    if unsafe { !(*sock).write_poll.get().is_null() } {
        return 0;
    }
    #[cfg(unix)]
    let fd = {
        use std::os::fd::FromRawFd;
        let original = fileno(sock);
        // SAFETY: fcntl does not borrow any memory and returns a fresh owned descriptor.
        let fd = unsafe { libc::fcntl(original, libc::F_DUPFD_CLOEXEC, 0) };
        if fd < 0 {
            return -errno();
        }
        // SAFETY: fcntl succeeded, and we own the returned descriptor.
        unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) }
    };
    #[cfg(windows)]
    let fd = {
        // SAFETY: a live socket and output parameter.
        let mut fd: uv::uv_os_fd_t = unsafe { mem::zeroed() };
        let status = unsafe { uv::uv_fileno(handle(sock), &raw mut fd) };
        if status < 0 {
            return status;
        }
        fd as uv::uv_os_sock_t
    };
    // SAFETY: a fresh poll record, pinned through its close callback.
    let poll = Box::into_raw(Box::new(WritePoll {
        handle: unsafe { mem::zeroed() },
        socket: sock,
        #[cfg(unix)]
        _fd: fd,
    }));
    // SAFETY: the live stream and its watch are on the same loop.
    let status = unsafe {
        #[cfg(unix)]
        let fd = std::os::fd::AsRawFd::as_raw_fd(&(*poll)._fd);
        uv::uv_poll_init_socket((*sock).event_loop, &raw mut (*poll).handle, fd)
    };
    if status < 0 {
        // SAFETY: libuv has no reference to a watch it refused to initialize.
        unsafe { drop(Box::from_raw(poll)) };
        return status;
    }
    // SAFETY: an initialized poll; `set_ref` below mirrors the owner's liveness.
    unsafe {
        (*sock).write_poll.set(poll);
        if uv::uv_has_ref(handle(sock)) == 0 {
            uv::uv_unref(poll.cast());
        }
    }
    // SAFETY: the watch remains live through its callback.
    let status = unsafe { uv::uv_poll_start(poll.cast(), uv::uv_poll_event_UV_WRITABLE as c_int, Some(direct_writable)) };
    if status < 0 {
        stop_write_poll(sock);
    }
    status
}

/// Attempts to send bytes without buffering the unsent suffix. A short write
/// arms one writable notification so the caller can retry with the remainder.
pub(super) fn write_direct(sock: *mut Socket, bytes: &[u8]) -> c_int {
    if bytes.is_empty() {
        return 0;
    }
    let status = try_write(sock, bytes);
    let count = match status {
        n if n >= 0 => n,
        uv::uv_errno_t_UV_EAGAIN => 0,
        error => return error,
    };
    if (count as usize) < bytes.len() {
        let status = start_write_poll(sock);
        if status < 0 {
            if count == 0 {
                return status;
            }
            // The caller already owns the accepted count; report the failed poll
            // at the next dispatch rather than losing that count.
            push_event(sock, Event::Writable(status));
        }
    }
    count
}

fn try_write(sock: *mut Socket, bytes: &[u8]) -> c_int {
    let count = bytes.len().min(c_int::MAX as usize);
    // SAFETY: the live span is borrowed only for this synchronous libuv call.
    unsafe {
        let buf = uv::uv_buf_init(bytes.as_ptr().cast_mut().cast(), count as u32);
        uv::uv_try_write(stream(sock), &buf, 1)
    }
}

/// Shuts down the receiving side without affecting pending writes.
pub(super) fn shutdown_read(sock: *mut Socket) {
    read_stop(sock);
    #[cfg(unix)]
    {
        let fd = fileno(sock);
        // SAFETY: libc only takes the FD by value.
        unsafe { libc::shutdown(fd, libc::SHUT_RD) };
    }
}

/// The immediate part of a stream write and whether the rest was submitted to
/// libuv. A synchronous write generates no `Written` event.
pub(super) struct WriteResult {
    pub written: usize,
    pub pending: Result<usize, c_int>,
}

/// Try the caller's bytes directly, without taking ownership across user code.
pub(super) fn write(sock: *mut Socket, bytes: Cow<'_, [u8]>) -> WriteResult {
    if bytes.is_empty() {
        return WriteResult { written: 0, pending: Ok(0) };
    }
    // uv_try_write returns a (signed) int count. A short write must not
    // submit the same prefix a second time. libuv declines if a prior write
    // is queued, so this never bypasses it.
    let took = try_write(sock, &bytes);
    let written = match took {
        n if n >= 0 => n as usize,
        uv::uv_errno_t_UV_EAGAIN | uv::uv_errno_t_UV_ENOSYS => 0,
        error => return WriteResult { written: 0, pending: Err(error) },
    };
    let pending = bytes.len() - written;
    if pending == 0 {
        return WriteResult { written, pending: Ok(0) };
    }
    let (bytes, start) = match bytes {
        Cow::Borrowed(b) => (b[written..].to_vec(), 0),
        Cow::Owned(b) => (b, written),
    };
    let request = Box::new(WriteData {
        // SAFETY: the request is initialized by uv_write.
        req: unsafe { mem::zeroed() },
        bytes, sock,
    });
    // The boxed allocation stays at this address until completion or refusal.
    let request = Box::into_raw(request);
    // SAFETY: request is live; uv_write copies the descriptors but borrows their
    // payload, which remains in request.bytes. Immediately on error we reclaim it.
    let status = unsafe {
        let rest = &(&(*request).bytes)[start..];
        let buf = |part: &[u8]| uv::uv_buf_init(part.as_ptr().cast_mut().cast(), part.len() as u32);
        if rest.len() <= u32::MAX as usize {
            uv::uv_write(&raw mut (*request).req, stream(sock), &buf(rest), 1, Some(on_write))
        } else {
            let bufs: Vec<_> = rest.chunks(u32::MAX as usize).map(buf).collect();
            uv::uv_write(&raw mut (*request).req, stream(sock), bufs.as_ptr(), bufs.len() as u32, Some(on_write))
        }
    };
    if status < 0 {
        // SAFETY: no callback will run for a refused request.
        unsafe { drop(Box::from_raw(request)) };
        return WriteResult { written, pending: Err(status) };
    }
    WriteResult { written, pending: Ok(pending) }
}

/// Shuts down the sending side of `sock` (`uv_shutdown`); its completion arrives as
/// [`Event::ShutDown`]. 0 or an errno.
pub(super) fn shutdown(sock: *mut Socket) -> c_int {
    let req = new_record::<uv::uv_shutdown_t>();
    // SAFETY: libuv finishes this request before freeing its stream.
    unsafe { (*req).data = sock.cast() };
    // SAFETY: a live, connected record and request.
    let status = unsafe { uv::uv_shutdown(req, stream(sock), Some(on_shutdown)) };
    if status < 0 {
        // SAFETY: libuv refused the shutdown; no callback owns the request.
        unsafe { drop(Box::from_raw(req)) };
        return status;
    }
    0
}

/// Closes `sock` at the loop's next turn (a TCP reset when `reset`); its close callback frees
/// the record. Idempotent.
pub(super) fn close(sock: *mut Socket, reset: bool) {
    stop_write_poll(sock);
    // SAFETY: a live record; the close callback frees it once.
    unsafe {
        if reset && (*sock).kind.get() == Kind::Tcp
            && uv::uv_tcp_close_reset((&raw mut (*sock).handle).cast::<uv::uv_tcp_t>(), Some(free_record::<Socket>)) == 0
        {
            return;
        }
        uv::uv_close(handle(sock), Some(free_record::<Socket>));
    }
}

/// References or unreferences `sock`, so it keeps the loop alive or not (`ref`/`unref`).
pub(super) fn set_ref(sock: *mut Socket, referenced: bool) {
    // SAFETY: a live record.
    unsafe {
        let set_ref = if referenced { uv::uv_ref } else { uv::uv_unref };
        set_ref(handle(sock));
        let poll = (*sock).write_poll.get();
        if !poll.is_null() {
            set_ref(poll.cast());
        }
    }
}

/// The socket's descriptor (`uv_fileno`), or `-1`.
pub(super) fn fileno(sock: *mut Socket) -> c_int {
    let mut fd: uv::uv_os_fd_t = 0;
    // SAFETY: a live record and out-parameter.
    let status = unsafe { uv::uv_fileno((&raw const (*sock).handle).cast::<uv::uv_handle_t>(), &raw mut fd) };
    if status < 0 { -1 } else { fd as c_int }
}

/// `(address, port, family)` of `sock`'s local (`peer` false) or remote end (family 4 or 6; a
/// pipe: `(path, 0, 0)`), or the errno.
pub(super) fn endpoint(sock: *mut Socket, peer: bool) -> Result<(String, u16, u8), c_int> {
    if kind_of(sock) == Kind::Pipe {
        let mut buffer = [0 as c_char; 256];
        let mut size = buffer.len();
        // SAFETY: a live record and a writable buffer of its stated size.
        let status = unsafe {
            if peer {
                uv::uv_pipe_getpeername(&raw const (*sock).handle, buffer.as_mut_ptr(), &raw mut size)
            } else {
                uv::uv_pipe_getsockname(&raw const (*sock).handle, buffer.as_mut_ptr(), &raw mut size)
            }
        };
        if status < 0 {
            return Err(-status);
        }
        let bytes: Vec<u8> = buffer[..size.min(buffer.len())].iter().map(|&c| c as u8).collect();
        return Ok((String::from_utf8_lossy(&bytes).into_owned(), 0, 0));
    }
    // SAFETY: an all-zero storage is a valid address buffer.
    let mut storage: uv::sockaddr_storage = unsafe { mem::zeroed() };
    let mut length = mem::size_of::<uv::sockaddr_storage>() as c_int;
    // SAFETY: a live record and a writable storage buffer of its stated size.
    let status = unsafe {
        if peer {
            uv::uv_tcp_getpeername((&raw const (*sock).handle).cast::<uv::uv_tcp_t>(), (&raw mut storage).cast::<uv::sockaddr>(), &raw mut length)
        } else {
            uv::uv_tcp_getsockname((&raw const (*sock).handle).cast::<uv::uv_tcp_t>(), (&raw mut storage).cast::<uv::sockaddr>(), &raw mut length)
        }
    };
    if status < 0 {
        return Err(-status);
    }
    let mut buffer = [0 as c_char; 96];
    match c_int::from(storage.ss_family) {
        libc::AF_INET => {
            // SAFETY: the kernel wrote a `sockaddr_in`; the buffer holds 96 bytes.
            let status = unsafe { uv::uv_ip4_name((&raw const storage).cast::<uv::sockaddr_in>(), buffer.as_mut_ptr(), buffer.len()) };
            if status < 0 {
                return Err(-status);
            }
            let address = unsafe { CStr::from_ptr(buffer.as_ptr()) }.to_string_lossy().into_owned();
            let port = u16::from_be(unsafe { (*((&raw const storage).cast::<uv::sockaddr_in>())).sin_port });
            Ok((address, port, 4))
        }
        libc::AF_INET6 => {
            // SAFETY: as above, for `sockaddr_in6`.
            let status = unsafe { uv::uv_ip6_name((&raw const storage).cast::<uv::sockaddr_in6>(), buffer.as_mut_ptr(), buffer.len()) };
            if status < 0 {
                return Err(-status);
            }
            let address = unsafe { CStr::from_ptr(buffer.as_ptr()) }.to_string_lossy().into_owned();
            let port = u16::from_be(unsafe { (*((&raw const storage).cast::<uv::sockaddr_in6>())).sin6_port });
            Ok((address, port, 6))
        }
        _ => Err(libc::EAFNOSUPPORT),
    }
}

/// Turns Nagle's algorithm off (`on`) or back on: 0 or an errno.
pub(super) fn set_no_delay(sock: *mut Socket, on: bool) -> c_int {
    // SAFETY: a live TCP record.
    let status = unsafe { uv::uv_tcp_nodelay((&raw mut (*sock).handle).cast::<uv::uv_tcp_t>(), c_int::from(on)) };
    status
}

/// Turns TCP keep-alive on or off, probing after `seconds` idle when positive: 0 or an errno.
pub(super) fn set_keep_alive(sock: *mut Socket, on: bool, seconds: u32) -> c_int {
    // SAFETY: a live TCP record.
    let status = unsafe { uv::uv_tcp_keepalive((&raw mut (*sock).handle).cast::<uv::uv_tcp_t>(), c_int::from(on), seconds) };
    status
}

/// Sets the type of service of `sock` (`IP_TOS`, else `IPV6_TCLASS`): 0 or an errno.
pub(super) fn set_type_of_service(sock: *mut Socket, tos: c_int) -> c_int {
    let fd = fileno(sock);
    if fd < 0 {
        return libc::EBADF;
    }
    let v4 = set_socket_option(fd, IPPROTO_IP, IP_TOS, tos);
    if v4 == 0 || set_socket_option(fd, IPPROTO_IPV6, IPV6_TCLASS, tos) == 0 {
        0
    } else {
        v4
    }
}

/// The type of service of `sock` (`IP_TOS`, else `IPV6_TCLASS`), or an errno.
pub(super) fn type_of_service(sock: *mut Socket) -> c_int {
    let fd = fileno(sock);
    if fd < 0 {
        return libc::EBADF;
    }
    let v4 = socket_option(fd, IPPROTO_IP, IP_TOS);
    if v4 >= 0 {
        return v4;
    }
    let v6 = socket_option(fd, IPPROTO_IPV6, IPV6_TCLASS);
    if v6 >= 0 { v6 } else { v4 }
}

/// `IPPROTO_IP` (the same number on every supported platform).
const IPPROTO_IP: c_int = 0;
/// `IP_TOS`: 1 on Unix, 3 on Windows.
#[cfg(unix)]
const IP_TOS: c_int = 1;
#[cfg(windows)]
const IP_TOS: c_int = 3;
/// `IPPROTO_IPV6`: 41 on Unix, 41 on Windows.
const IPPROTO_IPV6: c_int = 41;
/// `IPV6_TCLASS`: 61 on macOS, 67 on Linux, 39 on Windows.
#[cfg(target_os = "macos")]
const IPV6_TCLASS: c_int = 61;
#[cfg(any(target_os = "linux", target_os = "emscripten"))]
const IPV6_TCLASS: c_int = 67;
#[cfg(windows)]
const IPV6_TCLASS: c_int = 39;

/// Writes one int socket option on the descriptor `fd`: 0 or an errno.
fn set_socket_option(fd: c_int, level: c_int, option: c_int, value: c_int) -> c_int {
    let socket = fd as uv::uv_os_fd_t;
    #[cfg(unix)]
    let length = mem::size_of::<c_int>() as libc::socklen_t;
    #[cfg(windows)]
    let length = mem::size_of::<c_int>() as c_int;
    // SAFETY: a live int option on the socket's own descriptor.
    let done = unsafe { libc::setsockopt(socket, level, option, (&raw const value).cast(), length) };
    if done < 0 { -errno() } else { 0 }
}

/// Reads one int socket option on the descriptor `fd`: its value or an errno.
fn socket_option(fd: c_int, level: c_int, option: c_int) -> c_int {
    let socket = fd as uv::uv_os_fd_t;
    let mut value: c_int = 0;
    #[cfg(unix)]
    let mut length = mem::size_of::<c_int>() as libc::socklen_t;
    #[cfg(windows)]
    let mut length = mem::size_of::<c_int>() as c_int;
    // SAFETY: a live int option buffer on the socket's own descriptor.
    let done = unsafe { libc::getsockopt(socket, level, option, (&raw mut value).cast(), &raw mut length) };
    if done < 0 { -errno() } else { value }
}

/// The `SO_TYPE` of a socket descriptor (`SOCK_STREAM`, `SOCK_DGRAM`, ...), or -1. Used only to
/// guess the kind of a descriptor a `net.Socket` wraps; the stream itself is a libuv handle.
#[cfg(unix)]
pub(super) fn socket_type(fd: c_int) -> c_int {
    socket_option(fd, libc::SOL_SOCKET, libc::SO_TYPE)
}

// ---------------------------------------------------------------------------------------
// libuv callbacks: each queues one event for the owner's next dispatch (owner thread only).
// ---------------------------------------------------------------------------------------

/// The request is first so the completion callback can reclaim this entire allocation.
#[repr(C)]
struct WriteData {
    req: uv::uv_write_t,
    sock: *mut Socket,
    bytes: Vec<u8>,
}

/// libuv's connect callback: notes the settlement.
unsafe extern "C" fn on_connect(req: *mut uv::uv_connect_t, status: c_int) {
    // SAFETY: libuv returns the request it was given, exactly once.
    let req = unsafe { Box::from_raw(req) };
    push_event(req.data.cast(), Event::Connected(status));
}

/// libuv's write callback: notes the completion and frees the bytes.
unsafe extern "C" fn on_write(req: *mut uv::uv_write_t, status: c_int) {
    // SAFETY: req is the first field of the live WriteData libuv returns exactly once.
    let written = unsafe { uv::uv_write_nwritten(req) };
    let data = unsafe { Box::from_raw(req.cast::<WriteData>()) };
    push_event(data.sock, Event::Written { written, status });
}

/// libuv's shutdown callback: notes the completion.
unsafe extern "C" fn on_shutdown(req: *mut uv::uv_shutdown_t, status: c_int) {
    // SAFETY: libuv returns the request it was given, exactly once.
    let req = unsafe { Box::from_raw(req) };
    push_event(req.data.cast(), Event::ShutDown(status));
}

/// libuv's alloc callback: lends libuv the `onread` buffer, or one pooled read buffer.
unsafe extern "C" fn on_alloc(handle: *mut uv::uv_handle_t, _suggested: usize, buf: *mut uv::uv_buf_t) {
    // SAFETY: libuv hands the handle a callback belongs to.
    let sock = unsafe { (*handle).data as *mut Socket };
    // SAFETY: a live record.
    let dest = unsafe { (*sock).dest.get() };
    if !dest.is_null() {
        // A long-lived `onread` buffer; `on_read` does not reclaim it.
        // SAFETY: libuv lent a writable `uv_buf_t` out-parameter.
        unsafe {
            (*buf).base = dest.cast::<c_char>();
            (*buf).len = (*sock).dest_len.get();
        }
        return;
    }
    let buffer = READ_BUFFERS.with(|pool| pool.borrow_mut().pop()).unwrap_or_else(|| vec![0u8; READ_SIZE].into_boxed_slice());
    let base = buffer.as_ptr().cast_mut();
    let len = buffer.len();
    // libuv reads into the box until `on_read` reclaims it.
    mem::forget(buffer);
    // SAFETY: libuv lent a writable `uv_buf_t` out-parameter.
    unsafe {
        (*buf).base = base.cast::<c_char>();
        (*buf).len = len;
    }
}

/// libuv's read callback: copies the bytes out and notes the result, returning the buffer.
unsafe extern "C" fn on_read(stream: *mut uv::uv_stream_t, nread: isize, buf: *const uv::uv_buf_t) {
    // SAFETY: libuv hands the stream a callback belongs to.
    let sock = unsafe { (*stream).data as *mut Socket };
    // SAFETY: a live `uv_buf_t` filled by `on_alloc`.
    let (base, len) = unsafe { ((*buf).base, (*buf).len) };
    if base.is_null() {
        return;
    }
    // SAFETY: a live record.
    let pooled = unsafe { (*sock).dest.get().is_null() };
    if nread > 0 {
        let count = (nread as usize).min(len);
        // SAFETY: libuv filled `count` bytes at `base` (the buffer `on_alloc` lent).
        let bytes = unsafe { core::slice::from_raw_parts(base.cast::<u8>(), count) }.to_vec();
        push_event(sock, Event::Read(bytes));
    } else if nread == uv::uv_errno_t_UV_EOF as isize {
        push_event(sock, Event::Eof);
    } else if nread < 0 {
        let error = -(nread as c_int);
        if error != libc::EAGAIN && error != libc::EWOULDBLOCK && error != libc::EINTR {
            push_event(sock, Event::ReadError(error));
        }
    }
    if pooled {
        // SAFETY: the `len`-byte box `on_alloc` leaked; lent to libuv and reclaimed here.
        let buffer = unsafe { Box::from_raw(core::ptr::slice_from_raw_parts_mut(base.cast::<u8>(), len)) };
        READ_BUFFERS.with(|pool| pool.borrow_mut().push(buffer));
    }
}

/// libuv's connection callback: accepts the pending client and notes both.
unsafe extern "C" fn on_connection(server: *mut uv::uv_stream_t, status: c_int) {
    // SAFETY: libuv hands the stream a callback belongs to.
    let sock = unsafe { (*server).data as *mut Socket };
    if status < 0 {
        push_event(sock, Event::Accepted { client: core::ptr::null_mut(), status });
        return;
    }
    // SAFETY: a live record.
    let (kind, event_loop) = unsafe { ((*sock).kind.get(), (*sock).event_loop) };
    let client = match new_socket(event_loop, kind) {
        Ok(client) => client,
        Err(error) => {
            push_event(sock, Event::Accepted { client: core::ptr::null_mut(), status: error });
            return;
        }
    };
    // SAFETY: a live server and a fresh client of the same loop and kind.
    let accepted = unsafe { uv::uv_accept(server, stream(client)) };
    if accepted < 0 {
        // SAFETY: the fresh client above, closed once.
        unsafe { uv::uv_close(handle(client), Some(free_record::<Socket>)) };
        push_event(sock, Event::Accepted { client: core::ptr::null_mut(), status: accepted });
        return;
    }
    push_event(sock, Event::Accepted { client, status: 0 });
    #[cfg(unix)]
    if kind == Kind::Tcp {
        accept_extra_tcp(sock, event_loop);
    }
}

/// Drains additional already-queued TCP connections on `sock` in the same poll turn
/// (libuv's `uv__server_io` calls `accept` once per turn).
#[cfg(unix)]
fn accept_extra_tcp(sock: *mut Socket, event_loop: *mut uv::uv_loop_t) {
    const MAX_BATCH_ACCEPTS: usize = 64;
    let listen_fd = fileno(sock);
    if listen_fd < 0 {
        return;
    }
    for _ in 1..MAX_BATCH_ACCEPTS {
        #[cfg(target_os = "linux")]
        // SAFETY: `listen_fd` is a live non-blocking listening socket.
        let peer_fd = unsafe {
            libc::accept4(
                listen_fd,
                core::ptr::null_mut(),
                core::ptr::null_mut(),
                libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            )
        };
        #[cfg(not(target_os = "linux"))]
        // SAFETY: `listen_fd` is a live non-blocking listening socket.
        let peer_fd = unsafe { libc::accept(listen_fd, core::ptr::null_mut(), core::ptr::null_mut()) };
        if peer_fd < 0 {
            if errno() == libc::EINTR {
                continue;
            }
            break;
        }
        #[cfg(not(target_os = "linux"))]
        // SAFETY: `peer_fd` is a freshly accepted descriptor.
        if unsafe { libc::fcntl(peer_fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            unsafe { libc::close(peer_fd) };
            break;
        }
        let Ok(extra) = new_socket(event_loop, Kind::Tcp) else {
            // SAFETY: `peer_fd` is owned here and not yet adopted by libuv.
            unsafe { libc::close(peer_fd) };
            break;
        };
        // SAFETY: `extra` is a fresh TCP handle on `event_loop` and `peer_fd` is a live TCP socket;
        // `uv_tcp_open` sets non-blocking mode (and `SO_NOSIGPIPE` on Darwin).
        let status = unsafe {
            uv::uv_tcp_open((&raw mut (*extra).handle).cast::<uv::uv_tcp_t>(), peer_fd as uv::uv_os_sock_t)
        };
        if status < 0 {
            // SAFETY: libuv did not take `peer_fd`; close it and free the unused handle.
            unsafe {
                libc::close(peer_fd);
                uv::uv_close(handle(extra), Some(free_record::<Socket>));
            }
            break;
        }
        push_event(sock, Event::Accepted { client: extra, status: 0 });
    }
}

/// Queues `event` for the JS handle of `sock`.
fn push_event(sock: *mut Socket, event: Event) {
    // SAFETY: a live record.
    let id = unsafe { (*sock).id.get() };
    SINK.with(|sink| sink.borrow_mut().push_back(Report::Socket { id, event }));
}

// ---------------------------------------------------------------------------------------
// The `internal:net` functions.
// ---------------------------------------------------------------------------------------

/// libuv excludes Darwin from its load-balancing REUSEPORT flag. Bun uses
/// Darwin's own SO_REUSEPORT semantics there, before letting libuv bind.
#[cfg(target_os = "macos")]
fn open_reused_tcp(sock: *mut Socket, ipv6: bool) -> c_int {
    use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd};
    let family = if ipv6 { libc::AF_INET6 } else { libc::AF_INET };
    // SAFETY: the OS validates these scalar arguments and yields an owned fd.
    let fd = unsafe { libc::socket(family, libc::SOCK_STREAM, 0) };
    if fd < 0 {
        return -errno();
    }
    // SAFETY: `socket` succeeded above.
    let fd = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) };
    let raw = fd.as_raw_fd();
    // SAFETY: a live descriptor and scalar arguments. Do not leak it into exec.
    if unsafe { libc::fcntl(raw, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return -errno();
    }
    let status = set_socket_option(raw, libc::SOL_SOCKET, libc::SO_REUSEPORT, 1);
    if status < 0 {
        return status;
    }
    // SAFETY: a fresh libuv TCP handle and a live matching stream descriptor.
    let status = unsafe { uv::uv_tcp_open(handle(sock).cast(), raw) };
    if status == 0 {
        let _ = fd.into_raw_fd();
    }
    status
}

/// `listen(address, port, backlog, flags)`: a token for the bound TCP socket, or
/// `-errno`. Flags `1` (also boolean `true`) and `2` select IPv6-only and REUSEPORT respectively.
fn listen_native(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let address = text_arg(rt, arg(args, 0), "address")?;
    let port = port_arg(rt, arg(args, 1))?;
    let backlog = int_arg(rt, arg(args, 2), "backlog")?;
    let flags = arg(args, 3);
    let bits = if flags.is_int() { flags.as_int() } else { i64::from(flags == Value::TRUE) };
    let ipv6_only = bits & 1 != 0;
    let reuse_port = bits & 2 != 0;
    let event_loop = super::host::io_loop(vm_of(rt))?;
    let sock = match tcp(event_loop) {
        Ok(sock) => sock,
        Err(error) => return Ok(int_value(i64::from(error))),
    };
    #[cfg(target_os = "macos")]
    if reuse_port {
        let status = open_reused_tcp(sock, address.contains(':'));
        if status < 0 {
            close(sock, false);
            return Ok(int_value(i64::from(status)));
        }
    }
    #[cfg(target_os = "macos")]
    let reuse_port = false;
    let bound = bind_tcp(sock, &address, port, ipv6_only, reuse_port);
    if bound < 0 {
        close(sock, false);
        return Ok(int_value(i64::from(bound)));
    }
    let listening = listen(sock, backlog);
    if listening < 0 {
        close(sock, false);
        return Ok(int_value(i64::from(listening)));
    }
    super::host::attach_running(vm_of(rt))?;
    Ok(hold_bound(sock, false, None))
}

value_entry!(listen_entry, listen_native, a, b, c, d);
static LISTEN_SIG: NativeSig = value_sig(listen_entry as *const (), V4);

/// `listenUnix(path, backlog)`: a token for the bound listening pipe, or `-errno`.
fn listen_unix(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let path = string_arg(rt, arg(args, 0), "path")?;
    let backlog = int_arg(rt, arg(args, 1), "backlog")?;
    let shown = path.to_string_lossy().into_owned();
    let event_loop = super::host::io_loop(vm_of(rt))?;
    let sock = match pipe(event_loop) {
        Ok(sock) => sock,
        Err(error) => return Ok(int_value(i64::from(error))),
    };
    let bound = bind_pipe(sock, &shown);
    if bound < 0 {
        close(sock, false);
        return Ok(int_value(i64::from(bound)));
    }
    let listening = listen(sock, backlog);
    if listening < 0 {
        close(sock, false);
        return Ok(int_value(i64::from(listening)));
    }
    super::host::attach_running(vm_of(rt))?;
    Ok(hold_bound(sock, true, Some(shown)))
}

value_entry!(listen_unix_entry, listen_unix, a, b);
static LISTEN_UNIX_SIG: NativeSig = value_sig(listen_unix_entry as *const (), V2);

/// Holds a bound listening socket under a fresh token.
fn hold_bound(sock: *mut Socket, pipe: bool, path: Option<String>) -> Value {
    let token = next_token();
    BOUND.with(|bound| bound.borrow_mut().insert(token, Bound { sock, pipe, path }));
    int_value(token as i64)
}

fn next_token() -> u64 {
    NEXT_TOKEN.with(|next| {
        let token = next.get();
        next.set(token.checked_add(1).expect("network request ids"));
        token
    })
}

/// Runs the events libuv's callbacks queued this turn. Leave later reports in the queue
/// while invoking guest code: it can re-enter the host and drive other completions.
///
/// # Errors
/// What the stream layer's callbacks raise (uncatchable exceptions).
pub(super) fn dispatch(vm: &mut VmThread) -> PyResult<()> {
    let count = SINK.with_borrow(VecDeque::len);
    if count == 0 {
        return Ok(());
    }
    for _ in 0..count {
        match SINK.with_borrow_mut(VecDeque::pop_front) {
            Some(Report::Socket { id, event }) => super::node::net::deliver_event(vm, id, event)?,
            Some(Report::Lookup { id, result, direct }) => {
                let hv = super::host::host_value(vm)?;
                let Some((callback, frame)) = super::host::lookup_callbacks(&hv).borrow_mut().remove(&id) else {
                    continue; // A previous host on this thread was torn down.
                };
                abi::rooted(vm, 3, |vm, roots| {
                    roots.set(0, callback);
                    roots.set(1, frame);
                    let arg = if direct {
                        super::node::net::wrap_lookup(&mut vm.rt, result)?
                    } else {
                        lookup_value(&mut vm.rt, result)?
                    };
                    roots.set(2, arg);
                    super::host::run_io_callback(vm, hv, frame, callback, arg)
                })?;
            }
            None => break,
        }
    }
    super::host::checkpoint(vm)
}

// ---------------------------------------------------------------------------------------
// Name resolution.
// ---------------------------------------------------------------------------------------

const DNS_CACHE_TTL: Duration = Duration::from_secs(30);
const DNS_CACHE_MAX_ENTRIES: usize = 64;

pub(super) type Addresses = Arc<Vec<(String, u8)>>;
pub(super) type LookupResult = Result<Addresses, c_int>;

#[derive(Clone, Eq, PartialEq)]
struct LookupKey {
    host: CString,
    family: c_int,
    flags: c_int,
}

impl LookupKey {
    fn parse(rt: &mut Rt, args: &[Value]) -> PyResult<Self> {
        Ok(Self {
            host: string_arg(rt, arg(args, 0), "host")?,
            family: int_arg(rt, arg(args, 1), "family")?,
            flags: int_arg(rt, arg(args, 2), "flags")?,
        })
    }

    fn hints(&self) -> uv::addrinfo {
        // SAFETY: an all-zero addrinfo is a valid hints record.
        let mut hints: uv::addrinfo = unsafe { mem::zeroed() };
        hints.ai_family = match self.family {
            4 => libc::AF_INET,
            6 => libc::AF_INET6,
            _ => libc::AF_UNSPEC,
        };
        hints.ai_socktype = libc::SOCK_STREAM;
        hints.ai_flags = self.flags;
        hints
    }

    fn cached(&self) -> Option<Addresses> {
        let now = Instant::now();
        let cache = DNS_CACHE.lock().expect("DNS cache");
        cache.iter().find(|entry| &entry.key == self && entry.expires > now)
            .map(|entry| Arc::clone(&entry.addresses))
    }
}

struct DnsCacheEntry {
    key: LookupKey,
    expires: Instant,
    addresses: Addresses,
}

static DNS_CACHE: LazyLock<Mutex<VecDeque<DnsCacheEntry>>> = LazyLock::new(|| Mutex::new(VecDeque::new()));

/// Consumes libuv's result list; only successful, nonempty answers enter the bounded cache.
fn finish_lookup(key: LookupKey, status: c_int, found: *mut uv::addrinfo) -> LookupResult {
    let mut out = Vec::new();
    let mut entry = found;
    while !entry.is_null() {
        // SAFETY: a node of the live result list supplied by libuv.
        let info = unsafe { &*entry };
        if !info.ai_addr.is_null() {
            let mut buffer = [0 as c_char; 96];
            // SAFETY: ai_addr points to a sockaddr of ai_family.
            let (status, family) = unsafe {
                match info.ai_family {
                    libc::AF_INET => (uv::uv_ip4_name(info.ai_addr.cast(), buffer.as_mut_ptr(), buffer.len()), 4),
                    libc::AF_INET6 => (uv::uv_ip6_name(info.ai_addr.cast(), buffer.as_mut_ptr(), buffer.len()), 6),
                    _ => (-1, 0),
                }
            };
            if status == 0 {
                // SAFETY: libuv wrote a NUL-terminated numeric address.
                let text = unsafe { CStr::from_ptr(buffer.as_ptr()) }.to_string_lossy();
                if !out.iter().any(|(seen, _)| *seen == text) {
                    out.push((text.into_owned(), family));
                }
            }
        }
        entry = info.ai_next;
    }
    // SAFETY: the libuv result (possibly null), freed exactly once.
    unsafe { uv::uv_freeaddrinfo(found) };
    if status < 0 {
        return Err(status);
    }
    let addresses = Arc::new(out);
    if !addresses.is_empty() {
        let now = Instant::now();
        let mut cache = DNS_CACHE.lock().expect("DNS cache");
        cache.retain(|entry| entry.expires > now && entry.key != key);
        if cache.len() == DNS_CACHE_MAX_ENTRIES {
            cache.pop_front();
        }
        cache.push_back(DnsCacheEntry { key, expires: now + DNS_CACHE_TTL, addresses: Arc::clone(&addresses) });
    }
    Ok(addresses)
}

fn lookup_value(rt: &mut Rt, result: LookupResult) -> PyResult<Value> {
    let addresses = match result {
        Ok(addresses) => addresses,
        Err(status) => return Ok(int_value(i64::from(status))),
    };
    abi::rooted(rt, 2, |rt, roots| {
        let items = list::with_capacity(rt, addresses.len())?;
        roots.set(0, items.value(rt));
        for (text, family) in addresses.iter() {
            let text = new_str(rt, text)?;
            roots.set(1, text);
            let pair = list::from_slice(rt, &[text, int_value(i64::from(*family))])?;
            roots.set(1, pair);
            list::append(rt, items, pair)?;
        }
        Ok(items.value(rt))
    })
}

/// Bun's TCP and HTTP servers bind synchronously. libuv accepts a null loop in synchronous
/// mode; the call uses no host state and releases the interpreter lock.
fn lookup_sync(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let key = LookupKey::parse(rt, args)?;
    let result = if let Some(addresses) = key.cached() {
        Ok(addresses)
    } else {
        vm_of(rt).allow_threads(move || {
            // SAFETY: zero initializes the request, including its result pointer on early
            // failure. Without a callback libuv finishes before returning.
            unsafe {
                let mut req: uv::uv_getaddrinfo_t = mem::zeroed();
                let hints = key.hints();
                let status = uv::uv_getaddrinfo(core::ptr::null_mut(), &raw mut req, None, key.host.as_ptr(), core::ptr::null(), &raw const hints);
                finish_lookup(key, status, req.addrinfo)
            }
        })
    };
    lookup_value(rt, result)
}

value_entry!(lookup_sync_entry, lookup_sync, a, b, c);
static LOOKUP_SYNC_SIG: NativeSig = value_sig(lookup_sync_entry as *const (), V3);

/// The libuv request is the first field. No guest value leaves the traced owner host.
#[repr(C)]
struct LookupRequest {
    req: uv::uv_getaddrinfo_t,
    id: u64,
    key: LookupKey,
    direct: bool,
}

static DNS_IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);

/// A resolver request in flight on an owner loop, with the lookups that share its answer.
struct InFlight {
    event_loop: *mut uv::uv_loop_t,
    key: LookupKey,
    id: u64,
    waiters: Vec<(u64, bool)>,
}

/// Whether an outstanding DNS request could block a libuv pool join at shutdown.
pub(super) fn lookup_in_flight() -> bool {
    DNS_IN_FLIGHT.load(Ordering::Acquire) != 0
}

unsafe extern "C" fn on_lookup(req: *mut uv::uv_getaddrinfo_t, status: c_int, found: *mut uv::addrinfo) {
    // SAFETY: libuv returns the first field of the boxed record once, on the owner loop.
    let LookupRequest { key, id, direct, .. } = *unsafe { Box::from_raw(req.cast::<LookupRequest>()) };
    DNS_IN_FLIGHT.fetch_sub(1, Ordering::AcqRel);
    let result = finish_lookup(key, status, found);
    let waiters = IN_FLIGHT.with_borrow_mut(|pending| {
        let at = pending.iter().position(|request| request.id == id)?;
        Some(pending.swap_remove(at).waiters)
    });
    SINK.with_borrow_mut(|sink| {
        sink.push_back(Report::Lookup { id, result: result.clone(), direct });
        for (waiter, waiter_direct) in waiters.into_iter().flatten() {
            sink.push_back(Report::Lookup { id: waiter, result: result.clone(), direct: waiter_direct });
        }
    });
}

/// Resolves `key` directly on libuv's pool or joins an identical in-flight lookup; returns
/// `Some(result)` on a cache hit or synchronous submission failure without invoking `callback`.
fn submit_lookup(vm: &mut VmThread, key: LookupKey, callback: Value, direct: bool) -> PyResult<Option<LookupResult>> {
    if let Some(addresses) = key.cached() {
        return Ok(Some(Ok(addresses)));
    }
    abi::rooted(vm, 1, |vm, roots| {
        roots.set(0, callback);
        let hv = super::host::host_value(vm)?;
        let event_loop = super::host::io_loop(vm)?;
        let id = next_token();
        let joined = IN_FLIGHT.with_borrow_mut(|pending| {
            let request = pending.iter_mut().find(|request| request.event_loop == event_loop.as_ptr() && request.key == key)?;
            request.waiters.push((id, direct));
            Some(())
        });
        if joined.is_some() {
            // The request in flight keeps the loop alive and reports this id with its own.
            super::host::lookup_callbacks(&hv).borrow_mut().insert(id, (roots[0], super::host::async_frame(vm)));
            super::host::barrier(&vm.rt, hv);
            return Ok(None);
        }
        let hints = key.hints();
        let pending_key = key.clone();
        let req = Box::into_raw(Box::new(LookupRequest {
            // SAFETY: the empty request before uv_getaddrinfo initializes it.
            req: unsafe { mem::zeroed() }, id, key, direct,
        }));
        DNS_IN_FLIGHT.fetch_add(1, Ordering::AcqRel);
        // SAFETY: the loop and boxed record live through on_lookup; libuv copies the hints
        // and hostname before returning and cannot dispatch a completion until the next turn.
        let status = unsafe {
            uv::uv_getaddrinfo(event_loop.as_ptr(), req.cast(), Some(on_lookup), (*req).key.host.as_ptr(), core::ptr::null(), &raw const hints)
        };
        if status == 0 {
            IN_FLIGHT.with_borrow_mut(|pending| {
                pending.push(InFlight { event_loop: event_loop.as_ptr(), key: pending_key, id, waiters: Vec::new() });
            });
            super::host::lookup_callbacks(&hv).borrow_mut().insert(id, (roots[0], super::host::async_frame(vm)));
            super::host::barrier(&vm.rt, hv);
            // A Windows asyncio host arms polling only when the loop is already alive.
            if let Err(raised) = super::host::attach_running(vm) {
                super::host::lookup_callbacks(&hv).borrow_mut().remove(&id);
                return Err(raised);
            }
            return Ok(None);
        }
        DNS_IN_FLIGHT.fetch_sub(1, Ordering::AcqRel);
        // SAFETY: submission failed: no callback owns the box.
        drop(unsafe { Box::from_raw(req) });
        Ok(Some(Err(status)))
    })
}

/// Direct lookup for `node:net`: delivers a wrapped [`LookupResult`] to `callback` on async
/// completion, or returns `Some(result)` immediately on a cache hit / submission error.
pub(super) fn lookup_direct(
    vm: &mut VmThread,
    host: CString,
    family: c_int,
    flags: c_int,
    callback: Value,
) -> PyResult<Option<LookupResult>> {
    submit_lookup(vm, LookupKey { host, family, flags }, callback, true)
}

fn lookup(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let key = LookupKey::parse(rt, args)?;
    let callback = arg(args, 3);
    let vm = vm_of(rt);
    let Some(result) = submit_lookup(vm, key, callback, false)? else {
        return Ok(Value::UNDEFINED);
    };
    let immediate = lookup_value(&mut vm.rt, result)?;
    // Hits and submission errors have no active libuv request. A referenced immediate
    // captures the context and guarantees asynchronous delivery even if it is the last work.
    abi::rooted(vm, 1, |vm, roots| {
        roots.set(0, immediate);
        super::host::new_immediate(vm, callback, &[immediate])?;
        Ok(Value::UNDEFINED)
    })
}

value_entry!(lookup_entry, lookup, a, b, c, d);
static LOOKUP_SIG: NativeSig = value_sig(lookup_entry as *const (), V4);

/// `aiFlags()`.
fn ai_flags(rt: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    let flags = [libc::AI_ADDRCONFIG, libc::AI_V4MAPPED, libc::AI_ALL].map(|flag| int_value(i64::from(flag)));
    list::from_slice(rt, &flags)
}

value_entry!(ai_flags_entry, ai_flags,);
static AI_FLAGS_SIG: NativeSig = value_sig(ai_flags_entry as *const (), &[]);

// ---------------------------------------------------------------------------------------
// Arguments and the module.
// ---------------------------------------------------------------------------------------

fn text_arg(rt: &mut Rt, value: Value, what: &str) -> PyResult<String> {
    Gc::<Str>::downcast(value).map(rust_text).ok_or_else(|| type_error(rt, format_args!("internal:net: {what} must be a string")))
}

fn port_arg(rt: &mut Rt, value: Value) -> PyResult<u16> {
    let port = int_arg(rt, value, "port")?;
    u16::try_from(port).map_err(|_| type_error(rt, "internal:net: port must be in 0..65535"))
}

static NET_FUNCTIONS: &[MethodDef] = &[
    positional("listen", 4, listen_native).with_sig(&LISTEN_SIG),
    positional("listenUnix", 2, listen_unix).with_sig(&LISTEN_UNIX_SIG),
    positional("lookup", 4, lookup).with_sig(&LOOKUP_SIG),
    positional("lookupSync", 3, lookup_sync).with_sig(&LOOKUP_SYNC_SIG),
    positional("aiFlags", 0, ai_flags).with_sig(&AI_FLAGS_SIG),
];

/// The `internal:net` module object, built once per interpreter.
///
/// # Errors
/// Allocation failures.
pub(super) fn net_module(vm: &mut VmThread) -> PyResult<Value> {
    module(vm, &NET_MODULE, NET_FUNCTIONS)
}
