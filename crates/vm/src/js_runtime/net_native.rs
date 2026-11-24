//! `internal:net`: the TCP and Unix-domain socket natives behind `node:net`, `node:dns` and
//! `node:http` (`lib/ts/node/{net,dns,http}.ts`), on the host reactor of ADR 0185.
//!
//! Sockets are created non-blocking and close-on-exec (and, on macOS, without `SIGPIPE`).
//! The TS layer watches them with `internal:spawn`'s `watch`/`setEvents`/`setRef`/`unwatch`
//! and closes them with its `close`/`shutdownWrite`, as it does pipes. Failures come back as
//! negative errnos for the TS layer to turn into Node's errors; only argument mistakes raise.
//!
//! | Function | Result |
//! |---|---|
//! | `listen(address, port, backlog, ipv6Only)` | a listening socket bound to a numeric address |
//! | `listenUnix(path, backlog)` | a listening Unix-domain socket |
//! | `accept(fd)` | an accepted socket, or `-EAGAIN` when none is pending |
//! | `connect(address, port)` / `connectUnix(path)` | a socket whose connection is under way: it reports writable once settled, then `socketError` tells how |
//! | `socketError(fd)` | `0` or `-errno` (`SO_ERROR`) |
//! | `localAddress(fd)` / `remoteAddress(fd)` | `[address, port, family]` (family 4 or 6; a Unix socket: `[path, 0, 0]`) |
//! | `setNoDelay(fd, on)` / `setKeepAlive(fd, on, seconds)` | `0` or `-errno` |
//! | `readInto(fd, buffer, offset, max)` | bytes read into `buffer` at `offset` (`0`: end of file) |
//! | `send(fd, bytes, offset)` | bytes written from `offset` on (without `SIGPIPE`) |
//! | `sendStr(fd, text, latin1)` | zero-copy send for ASCII (or Latin-1) strings; `None` when JS encoding is required |
//! | `lookup(host, family, flags)` | `getaddrinfo`: `[[address, family], …]` in resolver order, or an error code (`ENOTFOUND`, `EAI_AGAIN`, …) |
//! | `aiFlags()` | `[AI_ADDRCONFIG, AI_V4MAPPED, AI_ALL]` |
//! | `parseHead(bytes, start, end, response, maxSize)` | an HTTP/1 message head (below) |
//! | `parseChunk(bytes, start, end)` | `[bodyStart, length]`, `0` if incomplete, or a negative chunk error |
//! | `isHttpToken(text)` / `hasInvalidHeaderChar(text)` | HTTP token and field-value validation |
//! | `lowerHttpHeader(text)` | ASCII header name in lowercase, or `None` for a non-ASCII name |
//! | `simpleHttpUrl(text)` | offsets and port for a canonical HTTP URL, or `None` for the full URL parser |
//!
//! `parseHead` reads the start line and header fields of an HTTP/1.x request (`response`
//! false) or response from `bytes[start..end]`, after optional empty lines. It returns `0`
//! while the head is incomplete, a negative [`HeadError`] for a malformed or oversized head,
//! or `[bodyStart, major, minor, methodOrStatus, urlOrReason, rawHeaders, flags, contentLength]`:
//! `rawHeaders` holds the alternating names and values; names keep
//! their case, values lose surrounding whitespace, both decoded as Latin-1. Lines end in CRLF
//! or a bare LF; obsolete line folding is rejected, as llhttp does by default.
//!
//! `lookup` blocks in `getaddrinfo` with the GIL released, as libuv's thread pool does; the
//! TS layer delivers its result asynchronously.

use core::ffi::c_int;
use core::mem;
use std::ffi::{CStr, CString};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use abi::Value;
use objects::list;
use objects::string;
use objects::{Gc, MethodDef, NativeSig, PyResult, Rt, SigArg, SigEffects, SigRet};
use objects::string::Str;

use super::spawn_native::{V1, V2, V3, errno, failure, int_arg, module, positional, string_arg, value_entry, value_sig};
use super::{arg, buffers, int_value, new_str, number_value, rust_text, type_error, vm_of};
use crate::VmThread;
use crate::registry::StateKey;

static NET_MODULE: StateKey = StateKey::new("js.internal_net");

const V4: &[SigArg] = &[SigArg::Value; 4];
const V5: &[SigArg] = &[SigArg::Value; 5];

// ---------------------------------------------------------------------------------------
// Socket addresses.
// ---------------------------------------------------------------------------------------

/// A numeric IP address with an optional IPv6 zone (`fe80::1%lo0`, `fe80::1%2`).
fn parse_ip(text: &str) -> Option<(IpAddr, u32)> {
    if let Ok(ip) = text.parse::<IpAddr>() {
        return Some((ip, 0));
    }
    let (address, zone) = text.split_once('%')?;
    let ip = address.parse::<Ipv6Addr>().ok()?;
    let scope = match zone.parse::<u32>() {
        Ok(index) => index,
        Err(_) => {
            let name = CString::new(zone).ok()?;
            // SAFETY: a live C string.
            let index = unsafe { libc::if_nametoindex(name.as_ptr()) };
            if index == 0 {
                return None;
            }
            index
        }
    };
    Some((IpAddr::V6(ip), scope))
}

/// The kernel form of `ip:port`.
fn inet_sockaddr(ip: IpAddr, scope: u32, port: u16) -> (libc::sockaddr_storage, libc::socklen_t) {
    // SAFETY: an all-zero sockaddr_storage is a valid value.
    let mut storage: libc::sockaddr_storage = unsafe { mem::zeroed() };
    let length = match ip {
        IpAddr::V4(v4) => {
            // SAFETY: sockaddr_storage is large and aligned enough for every address family.
            let sin = unsafe { &mut *(&raw mut storage).cast::<libc::sockaddr_in>() };
            sin.sin_family = libc::AF_INET as libc::sa_family_t;
            sin.sin_port = port.to_be();
            sin.sin_addr.s_addr = u32::from_ne_bytes(v4.octets());
            #[cfg(target_os = "macos")]
            {
                sin.sin_len = mem::size_of::<libc::sockaddr_in>() as u8;
            }
            mem::size_of::<libc::sockaddr_in>()
        }
        IpAddr::V6(v6) => {
            // SAFETY: as above.
            let sin6 = unsafe { &mut *(&raw mut storage).cast::<libc::sockaddr_in6>() };
            sin6.sin6_family = libc::AF_INET6 as libc::sa_family_t;
            sin6.sin6_port = port.to_be();
            sin6.sin6_addr.s6_addr = v6.octets();
            sin6.sin6_scope_id = scope;
            #[cfg(target_os = "macos")]
            {
                sin6.sin6_len = mem::size_of::<libc::sockaddr_in6>() as u8;
            }
            mem::size_of::<libc::sockaddr_in6>()
        }
    };
    (storage, length as libc::socklen_t)
}

/// The kernel form of a Unix-domain path, or `None` when it does not fit.
fn unix_sockaddr(path: &CStr) -> Option<(libc::sockaddr_storage, libc::socklen_t)> {
    // SAFETY: an all-zero sockaddr_storage is a valid value.
    let mut storage: libc::sockaddr_storage = unsafe { mem::zeroed() };
    // SAFETY: as in `inet_sockaddr`.
    let sun = unsafe { &mut *(&raw mut storage).cast::<libc::sockaddr_un>() };
    let bytes = path.to_bytes();
    if bytes.len() >= sun.sun_path.len() {
        return None;
    }
    sun.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (slot, &byte) in sun.sun_path.iter_mut().zip(bytes) {
        *slot = byte as libc::c_char;
    }
    let length = mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1;
    #[cfg(target_os = "macos")]
    {
        sun.sun_len = length as u8;
    }
    Some((storage, length as libc::socklen_t))
}

/// An address the kernel reported: `(address, port, family)`, family 4, 6 or 0 (Unix).
fn decode_sockaddr(storage: &libc::sockaddr_storage, length: libc::socklen_t) -> Option<(String, u16, u8)> {
    match c_int::from(storage.ss_family) {
        libc::AF_INET => {
            // SAFETY: the kernel wrote a sockaddr_in.
            let sin = unsafe { &*(&raw const *storage).cast::<libc::sockaddr_in>() };
            let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
            Some((ip.to_string(), u16::from_be(sin.sin_port), 4))
        }
        libc::AF_INET6 => {
            // SAFETY: the kernel wrote a sockaddr_in6.
            let sin6 = unsafe { &*(&raw const *storage).cast::<libc::sockaddr_in6>() };
            let ip = Ipv6Addr::from(sin6.sin6_addr.s6_addr);
            let mut text = ip.to_string();
            if sin6.sin6_scope_id != 0 {
                text.push('%');
                text.push_str(&scope_name(sin6.sin6_scope_id));
            }
            Some((text, u16::from_be(sin6.sin6_port), 6))
        }
        libc::AF_UNIX => {
            // SAFETY: the kernel wrote a sockaddr_un of `length` bytes.
            let sun = unsafe { &*(&raw const *storage).cast::<libc::sockaddr_un>() };
            let offset = mem::offset_of!(libc::sockaddr_un, sun_path);
            let available = (length as usize).saturating_sub(offset).min(sun.sun_path.len());
            let path: Vec<u8> = sun.sun_path[..available].iter().map(|&c| c as u8).take_while(|&b| b != 0).collect();
            Some((String::from_utf8_lossy(&path).into_owned(), 0, 0))
        }
        _ => None,
    }
}

/// An interface's name for an IPv6 zone (its index when it has none), as libuv prints it.
fn scope_name(index: u32) -> String {
    let mut name = [0 as libc::c_char; libc::IF_NAMESIZE];
    // SAFETY: a buffer of IF_NAMESIZE bytes, as the call requires.
    let found = unsafe { libc::if_indextoname(index, name.as_mut_ptr()) };
    if found.is_null() {
        return index.to_string();
    }
    // SAFETY: if_indextoname wrote a NUL-terminated name.
    unsafe { CStr::from_ptr(name.as_ptr()) }.to_string_lossy().into_owned()
}

// ---------------------------------------------------------------------------------------
// Sockets.
// ---------------------------------------------------------------------------------------

/// A non-blocking, close-on-exec stream socket of `family`, or `-errno`.
fn stream_socket(family: c_int) -> c_int {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: plain syscall.
        let fd = unsafe { libc::socket(family, libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC, 0) };
        if fd < 0 { -errno() } else { fd }
    }
    #[cfg(target_os = "macos")]
    {
        // SAFETY: plain syscall.
        let fd = unsafe { libc::socket(family, libc::SOCK_STREAM, 0) };
        if fd < 0 {
            return -errno();
        }
        prepare(fd);
        fd
    }
}

/// Close-on-exec, non-blocking and `SO_NOSIGPIPE` on a fresh macOS socket.
#[cfg(target_os = "macos")]
fn prepare(fd: c_int) {
    // SAFETY: flag changes on a descriptor this module just created.
    unsafe {
        libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
        let flags = libc::fcntl(fd, libc::F_GETFL);
        libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        let one: c_int = 1;
        libc::setsockopt(fd, libc::SOL_SOCKET, libc::SO_NOSIGPIPE, (&raw const one).cast(), 4);
    }
}

fn set_flag(fd: c_int, level: c_int, option: c_int, value: c_int) -> c_int {
    // SAFETY: a live int option on a caller-owned socket.
    let done = unsafe { libc::setsockopt(fd, level, option, (&raw const value).cast(), mem::size_of::<c_int>() as libc::socklen_t) };
    if done < 0 { -errno() } else { 0 }
}

/// Closes `fd` and returns `-error` (the errno of the failure that made it useless).
fn discard(fd: c_int, error: c_int) -> c_int {
    // SAFETY: closes a descriptor this module created.
    unsafe { libc::close(fd) };
    -error
}

/// Binds and listens on a fresh socket for `sockaddr`.
fn bind_listen(family: c_int, sockaddr: &libc::sockaddr_storage, length: libc::socklen_t, backlog: c_int, ipv6_only: bool) -> c_int {
    let fd = stream_socket(family);
    if fd < 0 {
        return fd;
    }
    if family != libc::AF_UNIX {
        // libuv sets SO_REUSEADDR on every TCP listener on Unix.
        set_flag(fd, libc::SOL_SOCKET, libc::SO_REUSEADDR, 1);
    }
    if family == libc::AF_INET6 {
        set_flag(fd, libc::IPPROTO_IPV6, libc::IPV6_V6ONLY, c_int::from(ipv6_only));
    }
    // SAFETY: a live address of `length` bytes.
    if unsafe { libc::bind(fd, (&raw const *sockaddr).cast(), length) } < 0 {
        return discard(fd, errno());
    }
    // SAFETY: plain syscall.
    if unsafe { libc::listen(fd, backlog) } < 0 {
        return discard(fd, errno());
    }
    fd
}

/// `listen(address, port, backlog, ipv6Only)`.
fn listen(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let address = text_arg(rt, arg(args, 0), "address")?;
    let port = port_arg(rt, arg(args, 1))?;
    let backlog = int_arg(rt, arg(args, 2), "backlog")?;
    let ipv6_only = arg(args, 3) == Value::TRUE;
    let Some((ip, scope)) = parse_ip(&address) else { return Ok(int_value(-i64::from(libc::EINVAL))) };
    let (sockaddr, length) = inet_sockaddr(ip, scope, port);
    let family = if ip.is_ipv4() { libc::AF_INET } else { libc::AF_INET6 };
    Ok(int_value(i64::from(bind_listen(family, &sockaddr, length, backlog, ipv6_only))))
}

value_entry!(listen_entry, listen, a, b, c, d);
static LISTEN_SIG: NativeSig = value_sig(listen_entry as *const (), V4);

/// `listenUnix(path, backlog)`.
fn listen_unix(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let path = string_arg(rt, arg(args, 0), "path")?;
    let backlog = int_arg(rt, arg(args, 1), "backlog")?;
    let Some((sockaddr, length)) = unix_sockaddr(&path) else { return Ok(int_value(-i64::from(libc::ENAMETOOLONG))) };
    Ok(int_value(i64::from(bind_listen(libc::AF_UNIX, &sockaddr, length, backlog, false))))
}

value_entry!(listen_unix_entry, listen_unix, a, b);
static LISTEN_UNIX_SIG: NativeSig = value_sig(listen_unix_entry as *const (), V2);

extern "C" fn accept_entry(fd: i32) -> i32 {
    loop {
        #[cfg(target_os = "linux")]
        // SAFETY: plain syscall; the peer address is not wanted.
        let accepted = unsafe { libc::accept4(fd, core::ptr::null_mut(), core::ptr::null_mut(), libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC) };
        #[cfg(target_os = "macos")]
        // SAFETY: as above.
        let accepted = unsafe { libc::accept(fd, core::ptr::null_mut(), core::ptr::null_mut()) };
        if accepted < 0 {
            let error = errno();
            if error == libc::EINTR {
                continue;
            }
            return -error;
        }
        #[cfg(target_os = "macos")]
        prepare(accepted);
        return accepted;
    }
}

/// `accept(fd)`.
fn accept(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let fd = int_arg(rt, arg(args, 0), "fd")?;
    Ok(int_value(i64::from(accept_entry(fd))))
}

static ACCEPT_SIG: NativeSig = NativeSig {
    entry: accept_entry as *const (),
    thread: false,
    args: &[SigArg::I32],
    ret: SigRet::I32,
    effects: SigEffects::WRITES,
};

/// Starts connecting a fresh socket of `family` to `sockaddr`.
fn start_connect(family: c_int, sockaddr: &libc::sockaddr_storage, length: libc::socklen_t) -> c_int {
    let fd = stream_socket(family);
    if fd < 0 {
        return fd;
    }
    // SAFETY: a live address of `length` bytes.
    if unsafe { libc::connect(fd, (&raw const *sockaddr).cast(), length) } == 0 {
        return fd;
    }
    match errno() {
        // An interrupted connect goes on asynchronously, as one in progress does.
        libc::EINTR | libc::EINPROGRESS => fd,
        error => discard(fd, error),
    }
}

/// `connect(address, port)`.
fn connect(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let address = text_arg(rt, arg(args, 0), "address")?;
    let port = port_arg(rt, arg(args, 1))?;
    let Some((ip, scope)) = parse_ip(&address) else { return Ok(int_value(-i64::from(libc::EINVAL))) };
    let (sockaddr, length) = inet_sockaddr(ip, scope, port);
    let family = if ip.is_ipv4() { libc::AF_INET } else { libc::AF_INET6 };
    Ok(int_value(i64::from(start_connect(family, &sockaddr, length))))
}

value_entry!(connect_entry, connect, a, b);
static CONNECT_SIG: NativeSig = value_sig(connect_entry as *const (), V2);

/// `connectUnix(path)`.
fn connect_unix(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let path = string_arg(rt, arg(args, 0), "path")?;
    let Some((sockaddr, length)) = unix_sockaddr(&path) else { return Ok(int_value(-i64::from(libc::ENAMETOOLONG))) };
    Ok(int_value(i64::from(start_connect(libc::AF_UNIX, &sockaddr, length))))
}

value_entry!(connect_unix_entry, connect_unix, a);
static CONNECT_UNIX_SIG: NativeSig = value_sig(connect_unix_entry as *const (), V1);

extern "C" fn socket_error_entry(fd: i32) -> i32 {
    let mut error: c_int = 0;
    let mut length = mem::size_of::<c_int>() as libc::socklen_t;
    // SAFETY: a live int and its length.
    if unsafe { libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_ERROR, (&raw mut error).cast(), &raw mut length) } < 0 {
        return -errno();
    }
    -error
}

/// `socketError(fd)`.
fn socket_error(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let fd = int_arg(rt, arg(args, 0), "fd")?;
    Ok(int_value(i64::from(socket_error_entry(fd))))
}

static SOCKET_ERROR_SIG: NativeSig = NativeSig {
    entry: socket_error_entry as *const (),
    thread: false,
    args: &[SigArg::I32],
    ret: SigRet::I32,
    effects: SigEffects::READS,
};

/// `[address, port, family]` of `fd`'s local (`peer` false) or remote end, or `-errno`.
fn endpoint(rt: &mut Rt, args: &[Value], peer: bool) -> PyResult<Value> {
    let fd = int_arg(rt, arg(args, 0), "fd")?;
    // SAFETY: an all-zero sockaddr_storage is a valid value.
    let mut storage: libc::sockaddr_storage = unsafe { mem::zeroed() };
    let mut length = mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
    let address = (&raw mut storage).cast::<libc::sockaddr>();
    // SAFETY: a live address buffer and its length.
    let done = unsafe { if peer { libc::getpeername(fd, address, &raw mut length) } else { libc::getsockname(fd, address, &raw mut length) } };
    if done < 0 {
        return Ok(failure());
    }
    let Some((text, port, family)) = decode_sockaddr(&storage, length) else {
        return Ok(int_value(-i64::from(libc::EAFNOSUPPORT)));
    };
    let text = new_str(rt, &text)?;
    list::from_slice(rt, &[text, int_value(i64::from(port)), int_value(i64::from(family))])
}

fn local_address(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    endpoint(rt, args, false)
}

fn remote_address(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    endpoint(rt, args, true)
}

value_entry!(local_address_entry, local_address, a);
static LOCAL_ADDRESS_SIG: NativeSig = value_sig(local_address_entry as *const (), V1);
value_entry!(remote_address_entry, remote_address, a);
static REMOTE_ADDRESS_SIG: NativeSig = value_sig(remote_address_entry as *const (), V1);

extern "C" fn no_delay_entry(fd: i32, on: bool) -> i32 {
    set_flag(fd, libc::IPPROTO_TCP, libc::TCP_NODELAY, c_int::from(on))
}

/// `setNoDelay(fd, on)`.
fn set_no_delay(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let fd = int_arg(rt, arg(args, 0), "fd")?;
    Ok(int_value(i64::from(no_delay_entry(fd, arg(args, 1) == Value::TRUE))))
}

static NO_DELAY_SIG: NativeSig = NativeSig {
    entry: no_delay_entry as *const (),
    thread: false,
    args: &[SigArg::I32, SigArg::Bool],
    ret: SigRet::I32,
    effects: SigEffects::WRITES,
};

extern "C" fn keep_alive_entry(fd: i32, on: bool, seconds: i32) -> i32 {
    let done = set_flag(fd, libc::SOL_SOCKET, libc::SO_KEEPALIVE, c_int::from(on));
    if done < 0 || !on || seconds <= 0 {
        return done;
    }
    // libuv's probe settings: the idle delay, then 1 s apart, 10 of them.
    #[cfg(target_os = "macos")]
    let idle = libc::TCP_KEEPALIVE;
    #[cfg(target_os = "linux")]
    let idle = libc::TCP_KEEPIDLE;
    let done = set_flag(fd, libc::IPPROTO_TCP, idle, seconds);
    if done < 0 {
        return done;
    }
    set_flag(fd, libc::IPPROTO_TCP, libc::TCP_KEEPINTVL, 1);
    set_flag(fd, libc::IPPROTO_TCP, libc::TCP_KEEPCNT, 10);
    0
}

/// `setKeepAlive(fd, on, seconds)`.
fn set_keep_alive(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let fd = int_arg(rt, arg(args, 0), "fd")?;
    let seconds = int_arg(rt, arg(args, 2), "seconds")?;
    Ok(int_value(i64::from(keep_alive_entry(fd, arg(args, 1) == Value::TRUE, seconds))))
}

static KEEP_ALIVE_SIG: NativeSig = NativeSig {
    entry: keep_alive_entry as *const (),
    thread: false,
    args: &[SigArg::I32, SigArg::Bool, SigArg::I32],
    ret: SigRet::I32,
    effects: SigEffects::WRITES,
};

/// `readInto(fd, buffer, offset, max)`.
fn read_into(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let fd = int_arg(rt, arg(args, 0), "fd")?;
    let offset = usize::try_from(int_arg(rt, arg(args, 2), "offset")?).unwrap_or(0);
    let max = usize::try_from(int_arg(rt, arg(args, 3), "max")?).unwrap_or(0);
    let got = buffers::with_target(rt, arg(args, 1), |bytes| {
        let Some(span) = bytes.get_mut(offset..) else { return -i64::from(libc::EINVAL) };
        let count = span.len().min(max);
        if count == 0 {
            return -i64::from(libc::EINVAL);
        }
        loop {
            // SAFETY: reads into a live, writable span of at least `count` bytes.
            let got = unsafe { libc::read(fd, span.as_mut_ptr().cast(), count) };
            if got >= 0 {
                return got as i64;
            }
            let error = errno();
            if error != libc::EINTR {
                return -i64::from(error);
            }
        }
    })?;
    Ok(int_value(got))
}

value_entry!(read_into_entry, read_into, a, b, c, d);
static READ_INTO_SIG: NativeSig = value_sig(read_into_entry as *const (), V4);

fn send_bytes(fd: c_int, rest: &[u8]) -> i64 {
    if rest.is_empty() {
        return 0;
    }
    #[cfg(target_os = "linux")]
    let flags = libc::MSG_NOSIGNAL;
    #[cfg(target_os = "macos")]
    let flags = 0;
    let mut plain = false;
    loop {
        // SAFETY: writes from a live, pinned span.
        let done = unsafe {
            if plain { libc::write(fd, rest.as_ptr().cast(), rest.len()) } else { libc::send(fd, rest.as_ptr().cast(), rest.len(), flags) }
        };
        if done >= 0 {
            return done as i64;
        }
        match errno() {
            libc::EINTR => {}
            // A pipe or terminal wrapped in a socket (`new net.Socket({ fd })`).
            libc::ENOTSOCK if !plain => plain = true,
            error => return -i64::from(error),
        }
    }
}

/// `send(fd, bytes, offset)`.
fn send(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let fd = int_arg(rt, arg(args, 0), "fd")?;
    let offset = usize::try_from(int_arg(rt, arg(args, 2), "offset")?).unwrap_or(0);
    let written = buffers::with_source(rt, arg(args, 1), |_, bytes| {
        Ok(send_bytes(fd, bytes.get(offset..).unwrap_or(&[])))
    })?;
    Ok(int_value(written))
}

value_entry!(send_entry, send, a, b, c);
static SEND_SIG: NativeSig = value_sig(send_entry as *const (), V3);

/// `sendStr(fd, text, latin1)`: zero-copy send for ASCII strings (and Latin-1 when `latin1` is
/// true). Returns `>= 0` bytes sent, `-errno` on OS error, or `None` when the string needs
/// JS-side encoding (`Buffer.from`).
fn send_str(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let fd = int_arg(rt, arg(args, 0), "fd")?;
    let Some(text) = Gc::<Str>::downcast(arg(args, 1)) else {
        return Ok(Value::NONE);
    };
    let latin1 = arg(args, 2) == Value::TRUE;
    let Some(bytes) = string::narrow_units(&text) else {
        return Ok(Value::NONE);
    };
    if !latin1 && !string::is_ascii(text) {
        return Ok(Value::NONE);
    }
    Ok(int_value(send_bytes(fd, bytes)))
}

value_entry!(send_str_entry, send_str, a, b, c);
static SEND_STR_SIG: NativeSig = value_sig(send_str_entry as *const (), V3);

// ---------------------------------------------------------------------------------------
// Name resolution.
// ---------------------------------------------------------------------------------------

/// Node's code for a `getaddrinfo` failure (`ENOTFOUND` for a name with no address).
fn resolver_code(code: c_int) -> &'static str {
    match code {
        libc::EAI_NONAME | libc::EAI_NODATA => "ENOTFOUND",
        libc::EAI_AGAIN => "EAI_AGAIN",
        libc::EAI_BADFLAGS => "EAI_BADFLAGS",
        libc::EAI_FAIL => "EAI_FAIL",
        libc::EAI_FAMILY => "EAI_FAMILY",
        libc::EAI_MEMORY => "EAI_MEMORY",
        libc::EAI_SERVICE => "EAI_SERVICE",
        libc::EAI_SOCKTYPE => "EAI_SOCKTYPE",
        libc::EAI_OVERFLOW => "EAI_OVERFLOW",
        _ => "EAI_FAIL",
    }
}

/// Short-lived cache for successful `getaddrinfo` results (avoids repeated resolver syscalls
/// for hot hosts like `"localhost"` while staying fresh for DNS/hosts changes).
const DNS_CACHE_TTL: Duration = Duration::from_secs(5);
const DNS_CACHE_MAX_ENTRIES: usize = 64;

#[derive(Clone, Eq, PartialEq)]
struct DnsCacheKey {
    host: Box<[u8]>,
    family: c_int,
    flags: c_int,
}

struct DnsCacheEntry {
    key: DnsCacheKey,
    expires: Instant,
    addresses: Vec<(String, u8)>,
}

static DNS_CACHE: LazyLock<Mutex<Vec<DnsCacheEntry>>> = LazyLock::new(|| Mutex::new(Vec::new()));

/// The stream addresses of `host` in resolver order, without duplicates.
fn resolve(host: &CStr, family: c_int, flags: c_int) -> Result<Vec<(String, u8)>, c_int> {
    let now = Instant::now();
    let host_bytes = host.to_bytes();
    if let Ok(cache) = DNS_CACHE.lock()
        && let Some(entry) = cache.iter().find(|entry| {
            entry.key.family == family
                && entry.key.flags == flags
                && entry.key.host.as_ref() == host_bytes
                && entry.expires > now
        })
    {
        return Ok(entry.addresses.clone());
    }
    // SAFETY: an all-zero addrinfo is a valid hints record.
    let mut hints: libc::addrinfo = unsafe { mem::zeroed() };
    hints.ai_family = match family {
        4 => libc::AF_INET,
        6 => libc::AF_INET6,
        _ => libc::AF_UNSPEC,
    };
    hints.ai_socktype = libc::SOCK_STREAM;
    hints.ai_flags = flags;
    let mut found: *mut libc::addrinfo = core::ptr::null_mut();
    // SAFETY: live strings and hints; `found` receives a list freed below.
    let code = unsafe { libc::getaddrinfo(host.as_ptr(), core::ptr::null(), &raw const hints, &raw mut found) };
    if code != 0 {
        return Err(code);
    }
    let mut out: Vec<(String, u8)> = Vec::new();
    let mut entry = found;
    while !entry.is_null() {
        // SAFETY: a node of the list getaddrinfo returned.
        let info = unsafe { &*entry };
        if !info.ai_addr.is_null() && (info.ai_addrlen as usize) <= mem::size_of::<libc::sockaddr_storage>() {
            // SAFETY: an all-zero sockaddr_storage is a valid value.
            let mut storage: libc::sockaddr_storage = unsafe { mem::zeroed() };
            // SAFETY: copies `ai_addrlen` bytes of a live address into storage that holds them.
            unsafe { core::ptr::copy_nonoverlapping(info.ai_addr.cast::<u8>(), (&raw mut storage).cast::<u8>(), info.ai_addrlen as usize) };
            if let Some((text, _, family @ (4 | 6))) = decode_sockaddr(&storage, info.ai_addrlen)
                && !out.iter().any(|(seen, _)| *seen == text)
            {
                out.push((text, family));
            }
        }
        entry = info.ai_next;
    }
    // SAFETY: the list getaddrinfo returned, freed once.
    unsafe { libc::freeaddrinfo(found) };
    if let Ok(mut cache) = DNS_CACHE.lock() {
        cache.retain(|entry| entry.expires > now);
        if let Some(existing) = cache.iter_mut().find(|entry| {
            entry.key.family == family
                && entry.key.flags == flags
                && entry.key.host.as_ref() == host_bytes
        }) {
            existing.expires = now + DNS_CACHE_TTL;
            existing.addresses = out.clone();
        } else {
            if cache.len() >= DNS_CACHE_MAX_ENTRIES {
                cache.remove(0);
            }
            cache.push(DnsCacheEntry {
                key: DnsCacheKey {
                    host: host_bytes.into(),
                    family,
                    flags,
                },
                expires: now + DNS_CACHE_TTL,
                addresses: out.clone(),
            });
        }
    }
    Ok(out)
}

/// `lookup(host, family, flags)`.
fn lookup(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let host = string_arg(rt, arg(args, 0), "host")?;
    let family = int_arg(rt, arg(args, 1), "family")?;
    let flags = int_arg(rt, arg(args, 2), "flags")?;
    let resolved = vm_of(rt).allow_threads(move || resolve(&host, family, flags));
    match resolved {
        Err(code) => new_str(rt, resolver_code(code)),
        Ok(addresses) => {
            let items = list::with_capacity(rt, addresses.len())?;
            for (text, family) in addresses {
                let text = new_str(rt, &text)?;
                let pair = list::from_slice(rt, &[text, int_value(i64::from(family))])?;
                list::append(rt, items, pair)?;
            }
            Ok(items.value(rt))
        }
    }
}

value_entry!(lookup_entry, lookup, a, b, c);
static LOOKUP_SIG: NativeSig = value_sig(lookup_entry as *const (), V3);

/// `aiFlags()`.
fn ai_flags(rt: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    let flags = [libc::AI_ADDRCONFIG, libc::AI_V4MAPPED, libc::AI_ALL].map(|flag| int_value(i64::from(flag)));
    list::from_slice(rt, &flags)
}

value_entry!(ai_flags_entry, ai_flags,);
static AI_FLAGS_SIG: NativeSig = value_sig(ai_flags_entry as *const (), &[]);

// ---------------------------------------------------------------------------------------
// HTTP/1 message heads.
// ---------------------------------------------------------------------------------------

/// Why a head is malformed; `parseHead` returns the negated value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HeadError {
    Method = 1,
    Url = 2,
    Version = 3,
    Status = 4,
    HeaderToken = 5,
    HeaderValue = 6,
    Overflow = 7,
    LineEnd = 8,
    ContentLength,
    DuplicateLength,
    AmbiguousFraming,
    TransferEncoding,
}

type Field = ((usize, usize), (usize, usize));
const INLINE_HEADER_FIELDS: usize = 4;

/// A parsed head: offsets into the parsed slice.
#[derive(Debug, PartialEq, Eq)]
struct Head {
    body: usize,
    major: u8,
    minor: u8,
    /// The method (requests) or the reason phrase (responses).
    first: (usize, usize),
    /// The target (requests).
    second: (usize, usize),
    status: u16,
    inline_fields: [Field; INLINE_HEADER_FIELDS],
    inline_len: usize,
    overflow: Vec<Field>,
}

impl Head {
    fn push_field(&mut self, field: Field) {
        if let Some(slot) = self.inline_fields.get_mut(self.inline_len) {
            *slot = field;
            self.inline_len += 1;
        } else {
            self.overflow.push(field);
        }
    }

    fn fields(&self) -> impl Iterator<Item = &Field> {
        self.inline_fields[..self.inline_len].iter().chain(&self.overflow)
    }
}

const HTTP_TOKEN: [bool; 128] = {
    let mut table = [false; 128];
    let mut b = 0;
    while b < table.len() {
        table[b] = matches!(b as u8, b'0'..=b'9' | b'A'..=b'Z' | b'a'..=b'z'
            | b'!' | b'#' | b'$' | b'%' | b'&' | b'\'' | b'*' | b'+' | b'-'
            | b'.' | b'^' | b'_' | b'`' | b'|' | b'~');
        b += 1;
    }
    table
};
const HTTP_FIELD_VALUE: [bool; 128] = {
    let mut table = [false; 128];
    table[9] = true;
    let mut b = 0x20;
    while b < 0x7f {
        table[b] = true;
        b += 1;
    }
    table
};

/// RFC 9110 `tchar`.
fn is_token(byte: u8) -> bool {
    byte.is_ascii() && HTTP_TOKEN[usize::from(byte)]
}

/// A field-value or reason-phrase byte: HTAB, visible ASCII, space and obs-text.
fn is_text(byte: u8) -> bool {
    !byte.is_ascii() || HTTP_FIELD_VALUE[usize::from(byte)]
}

fn latin1_all(text: Gc<Str>, accept: impl Fn(u8) -> bool) -> bool {
    if let Some(bytes) = string::narrow_units(&text) {
        bytes.iter().copied().all(accept)
    } else {
        string::code_points(text).all(|c| u8::try_from(c).is_ok_and(&accept))
    }
}

extern "C" fn http_token_entry(value: Value) -> bool {
    Gc::<Str>::downcast(value).is_some_and(|s| string::len(s) != 0 && latin1_all(s, is_token))
}

extern "C" fn invalid_http_value_entry(value: Value) -> bool {
    !Gc::<Str>::downcast(value).is_some_and(|s| latin1_all(s, is_text))
}

const fn string_test(entry: extern "C" fn(Value) -> bool) -> NativeSig {
    NativeSig { entry: entry as *const (), thread: false, args: V1, ret: SigRet::Bool, effects: SigEffects::PURE }
}

static HTTP_TOKEN_SIG: NativeSig = string_test(http_token_entry);
static HTTP_VALUE_SIG: NativeSig = string_test(invalid_http_value_entry);

fn http_token(_: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    Ok(Value::from_bool(http_token_entry(arg(args, 0))))
}

fn invalid_http_value(_: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    Ok(Value::from_bool(invalid_http_value_entry(arg(args, 0))))
}

fn lower_http_header(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let value = arg(args, 0);
    let Some(text) = Gc::<Str>::downcast(value).filter(|s| string::is_ascii(*s)) else {
        return Ok(Value::NONE);
    };
    let bytes = string::narrow_units(&text).expect("ASCII is narrow");
    if !bytes.iter().any(u8::is_ascii_uppercase) {
        return Ok(value);
    }
    string::from_ascii_fn(rt, bytes.len(), |out| {
        out.copy_from_slice(bytes);
        out.make_ascii_lowercase();
    })
}

value_entry!(lower_http_header_entry, lower_http_header, a);
static LOWER_HTTP_HEADER_SIG: NativeSig = value_sig(lower_http_header_entry as *const (), V1);

// A fast path for URLs whose WHATWG serialization already matches the input.
fn simple_http_url_parts(bytes: &[u8]) -> Option<(usize, usize, u16)> {
    const PREFIX: &[u8] = b"http://";
    let rest = bytes.strip_prefix(PREFIX)?;
    let colon = rest.iter().position(|&b| b == b':')?;
    let host = &rest[..colon];
    let last = host.rsplit(|&b| b == b'.').next()?;
    if !last.first().is_some_and(u8::is_ascii_lowercase) {
        if core::str::from_utf8(host).ok()?.parse::<Ipv4Addr>().is_err() {
            return None;
        }
    } else if !host.split(|&b| b == b'.').all(|label| {
        !label.is_empty()
            && !label.starts_with(b"xn--")
            && label.iter().all(|&b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-'))
    }) {
        return None;
    }

    let rest = &rest[colon + 1..];
    let slash = rest.iter().position(|&b| b == b'/')?;
    let digits = &rest[..slash];
    if digits.is_empty() || (digits.len() > 1 && digits[0] == b'0') {
        return None;
    }
    let mut port = 0_u16;
    for &digit in digits {
        if !digit.is_ascii_digit() {
            return None;
        }
        port = port.checked_mul(10)?.checked_add(u16::from(digit - b'0'))?;
    }
    // The URL serializer would remove the explicit default port.
    if port == 80 {
        return None;
    }
    if !rest[slash..].split(|&b| b == b'/').all(|part| {
        !matches!(part, b"." | b"..")
            && part.iter().all(|&b| matches!(b, b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9'
                | b'_' | b'~' | b'!' | b'$' | b'&' | b'\'' | b'(' | b')' | b'*'
                | b'+' | b',' | b';' | b'=' | b':' | b'.' | b'-'))
    }) {
        return None;
    }
    let host_end = PREFIX.len() + colon;
    Some((host_end, host_end + 1 + slash, port))
}

fn simple_http_url(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let Some(text) = Gc::<Str>::downcast(arg(args, 0)) else {
        return Ok(Value::NONE);
    };
    let Some((host_end, path_start, port)) = string::narrow_units(&text).and_then(simple_http_url_parts) else {
        return Ok(Value::NONE);
    };
    list::from_slice(rt, &[int_value(host_end as i64), int_value(path_start as i64), int_value(i64::from(port))])
}

value_entry!(simple_http_url_entry, simple_http_url, a);
static SIMPLE_HTTP_URL_SIG: NativeSig = value_sig(simple_http_url_entry as *const (), V1);

// `HTTPParser` in node:http consumes these flags after dispatching the headers callback.
const CHUNKED: u8 = 1;
const KEEP_ALIVE: u8 = 2;
const UPGRADE: u8 = 4;
const HOST: u8 = 8;
const EXPECT: u8 = 16;
const BODYLESS: u8 = 32;

#[derive(Default)]
struct Framing {
    length: Option<f64>,
    transfer: bool,
    chunked: bool,
    close: bool,
    keep_alive: bool,
    connection_upgrade: bool,
    upgrade: bool,
    flags: u8,
}

impl Framing {
    /// Interpret all fields, including those beyond the user-visible header-pair limit.
    fn field(&mut self, name: &[u8], value: &[u8]) -> Result<(), HeadError> {
        match name.len() {
            4 if name.eq_ignore_ascii_case(b"host") => self.flags |= HOST,
            6 if name.eq_ignore_ascii_case(b"expect") => self.flags |= EXPECT,
            7 if name.eq_ignore_ascii_case(b"upgrade") => self.upgrade = true,
            10 if name.eq_ignore_ascii_case(b"connection") => {
                for token in value.split(|&b| b == b',').map(trim_token) {
                    if token.eq_ignore_ascii_case(b"close") {
                        self.close = true;
                    } else if token.eq_ignore_ascii_case(b"keep-alive") {
                        self.keep_alive = true;
                    } else if token.eq_ignore_ascii_case(b"upgrade") {
                        self.connection_upgrade = true;
                    }
                }
            }
            14 if name.eq_ignore_ascii_case(b"content-length") => {
                if value.is_empty() { return Err(HeadError::ContentLength); }
                let mut length = 0.0;
                for &digit in value {
                    if !digit.is_ascii_digit() { return Err(HeadError::ContentLength); }
                    length = length * 10.0 + f64::from(digit - b'0');
                }
                if self.length.replace(length).is_some_and(|previous| previous != length) {
                    return Err(HeadError::DuplicateLength);
                }
            }
            17 if name.eq_ignore_ascii_case(b"transfer-encoding") => {
                self.transfer = true;
                let last = value.rsplit(|&b| b == b',').next().unwrap_or_default();
                self.chunked = trim_token(last).eq_ignore_ascii_case(b"chunked");
            }
            _ => {}
        }
        Ok(())
    }

    fn finish(&self, head: &Head, response: bool) -> Result<u8, HeadError> {
        if !response && self.transfer {
            if self.length.is_some() { return Err(HeadError::AmbiguousFraming); }
            if !self.chunked { return Err(HeadError::TransferEncoding); }
        }
        let mut flags = self.flags;
        if self.chunked { flags |= CHUNKED; }
        if self.connection_upgrade && self.upgrade { flags |= UPGRADE; }
        let bodyless = response && (matches!(head.status, 204 | 304) || (100..200).contains(&head.status));
        if bodyless { flags |= BODYLESS; }
        let eof_body = response && !bodyless && !self.chunked && self.length.is_none();
        if !eof_body && !self.close && ((head.major, head.minor) >= (1, 1) || self.keep_alive) {
            flags |= KEEP_ALIVE;
        }
        Ok(flags)
    }
}

/// JS `trim` on a token from a validated Latin-1 field (other control bytes were rejected).
fn trim_token(mut value: &[u8]) -> &[u8] {
    while let [b' ' | b'\t' | 0xa0, rest @ ..] = value { value = rest; }
    while let [rest @ .., b' ' | b'\t' | 0xa0] = value { value = rest; }
    value
}

/// The next line from `from`: `(content end, next line start)`, or `None` when it is not
/// complete. A CR must end the line.
fn line(bytes: &[u8], from: usize) -> Result<Option<(usize, usize)>, HeadError> {
    let Some(newline) = bytes[from..].iter().position(|&b| b == b'\n') else { return Ok(None) };
    let newline = from + newline;
    let end = if newline > from && bytes[newline - 1] == b'\r' { newline - 1 } else { newline };
    if bytes[from..end].contains(&b'\r') {
        return Err(HeadError::LineEnd);
    }
    Ok(Some((end, newline + 1)))
}

/// `HTTP/<digit>.<digit>`.
fn version(text: &[u8]) -> Result<(u8, u8), HeadError> {
    match text {
        [b'H', b'T', b'T', b'P', b'/', major, b'.', minor] if major.is_ascii_digit() && minor.is_ascii_digit() => {
            Ok((major - b'0', minor - b'0'))
        }
        _ => Err(HeadError::Version),
    }
}

fn parse_head(bytes: &[u8], response: bool, max: usize) -> Result<Option<Head>, HeadError> {
    let mut at = 0;
    while at < bytes.len() && (bytes[at] == b'\r' || bytes[at] == b'\n') {
        at += 1;
    }
    let incomplete = |at: usize| if bytes.len() - at > max { Err(HeadError::Overflow) } else { Ok(None) };
    let origin = at;
    let Some((end, mut next)) = line(bytes, at)? else { return incomplete(origin) };
    let start = &bytes[at..end];
    let mut head = Head {
        body: 0, major: 1, minor: 1, first: (0, 0), second: (0, 0), status: 0,
        inline_fields: [((0, 0), (0, 0)); INLINE_HEADER_FIELDS], inline_len: 0, overflow: Vec::new(),
    };
    if response {
        let (major, minor) = version(start.get(..8).ok_or(HeadError::Version)?)?;
        head.major = major;
        head.minor = minor;
        let rest = &start[8..];
        let [b' ', a, b, c, tail @ ..] = rest else { return Err(HeadError::Status) };
        if !(a.is_ascii_digit() && b.is_ascii_digit() && c.is_ascii_digit()) || (tail.first().is_some_and(|&t| t != b' ')) {
            return Err(HeadError::Status);
        }
        head.status = u16::from(a - b'0') * 100 + u16::from(b - b'0') * 10 + u16::from(c - b'0');
        if head.status < 100 {
            return Err(HeadError::Status);
        }
        let reason = tail.get(1..).unwrap_or(&[]);
        if !reason.iter().all(|&byte| is_text(byte)) {
            return Err(HeadError::Status);
        }
        let reason_start = at + 12 + usize::from(!tail.is_empty());
        head.first = (reason_start, end);
    } else {
        let method_end = start.iter().position(|&b| b == b' ').ok_or(HeadError::Method)?;
        if method_end == 0 || !start[..method_end].iter().all(|&b| is_token(b)) {
            return Err(HeadError::Method);
        }
        let rest = &start[method_end + 1..];
        let target_end = rest.iter().position(|&b| b == b' ').ok_or(HeadError::Version)?;
        let target = &rest[..target_end];
        if target.is_empty() || !target.iter().all(|&b| b > 0x20 && b != 0x7F) {
            return Err(HeadError::Url);
        }
        let (major, minor) = version(&rest[target_end + 1..])?;
        head.major = major;
        head.minor = minor;
        head.first = (at, at + method_end);
        head.second = (at + method_end + 1, at + method_end + 1 + target_end);
    }
    loop {
        if next - origin > max {
            return Err(HeadError::Overflow);
        }
        let Some((end, after)) = line(bytes, next)? else { return incomplete(origin) };
        let field = &bytes[next..end];
        if field.is_empty() {
            head.body = after;
            return Ok(Some(head));
        }
        let colon = field.iter().position(|&b| b == b':').ok_or(HeadError::HeaderToken)?;
        if colon == 0 || !field[..colon].iter().all(|&b| is_token(b)) {
            return Err(HeadError::HeaderToken);
        }
        let mut value_start = colon + 1;
        let mut value_end = field.len();
        while value_start < value_end && (field[value_start] == b' ' || field[value_start] == b'\t') {
            value_start += 1;
        }
        while value_end > value_start && (field[value_end - 1] == b' ' || field[value_end - 1] == b'\t') {
            value_end -= 1;
        }
        if !field[value_start..value_end].iter().all(|&byte| is_text(byte)) {
            return Err(HeadError::HeaderValue);
        }
        head.push_field(((next, next + colon), (next + value_start, next + value_end)));
        next = after;
    }
}

/// `parseHead(bytes, start, end, response, maxSize)`.
fn parse_head_native(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let start = usize::try_from(int_arg(rt, arg(args, 1), "start")?).unwrap_or(0);
    let end = usize::try_from(int_arg(rt, arg(args, 2), "end")?).unwrap_or(0);
    let response = arg(args, 3) == Value::TRUE;
    let max = usize::try_from(int_arg(rt, arg(args, 4), "maxSize")?).unwrap_or(0);
    buffers::with_source(rt, arg(args, 0), |rt, bytes| {
        let end = end.min(bytes.len());
        let bytes = &bytes[start.min(end)..end];
        let head = match parse_head(bytes, response, max) {
            Ok(Some(head)) => head,
            Ok(None) => return Ok(int_value(0)),
            Err(error) => return Ok(int_value(-(error as i64))),
        };
        let items = list::with_capacity(rt, 8)?;
        list::append(rt, items, int_value((start + head.body) as i64))?;
        list::append(rt, items, int_value(i64::from(head.major)))?;
        list::append(rt, items, int_value(i64::from(head.minor)))?;
        if response {
            list::append(rt, items, int_value(i64::from(head.status)))?;
            let reason = string::from_latin1(rt, &bytes[head.first.0..head.first.1])?;
            list::append(rt, items, reason)?;
        } else {
            let method = string::from_latin1(rt, &bytes[head.first.0..head.first.1])?;
            list::append(rt, items, method)?;
            let target = string::from_latin1(rt, &bytes[head.second.0..head.second.1])?;
            list::append(rt, items, target)?;
        }
        let raw = list::with_capacity(rt, 2 * (head.inline_len + head.overflow.len()))?;
        list::append(rt, items, raw.value(rt))?;
        let mut framing = Framing::default();
        for &((a, b), (c, d)) in head.fields() {
            let (name, value) = (&bytes[a..b], &bytes[c..d]);
            if let Err(error) = framing.field(name, value) {
                return Ok(int_value(-(error as i64)));
            }
            // SAFETY: the token predicate accepted every byte in this header name.
            let name = unsafe { string::from_ascii_unchecked(rt, name)? };
            list::append(rt, raw, name)?;
            let value = string::from_latin1(rt, value)?;
            list::append(rt, raw, value)?;
        }
        let flags = match framing.finish(&head, response) {
            Ok(flags) => flags,
            Err(error) => return Ok(int_value(-(error as i64))),
        };
        list::append(rt, items, int_value(i64::from(flags)))?;
        list::append(rt, items, number_value(framing.length.unwrap_or(-1.0)))?;
        Ok(items.value(rt))
    })
}

value_entry!(parse_head_entry, parse_head_native, a, b, c, d, e);
static PARSE_HEAD_SIG: NativeSig = value_sig(parse_head_entry as *const (), V5);

#[derive(Debug, Eq, PartialEq)]
enum ChunkError { Size = 1, Overflow, LineEnd }

/// A chunk-size line, without the body. Keep the length exact in a JS Number.
fn chunk_line(bytes: &[u8]) -> Result<Option<(usize, u64)>, ChunkError> {
    let Some(lf) = bytes.iter().position(|&byte| byte == b'\n') else {
        return if bytes.len() > 4096 { Err(ChunkError::Size) } else { Ok(None) };
    };
    let line = bytes[..lf].strip_suffix(b"\r").unwrap_or(&bytes[..lf]);
    let mut size = 0u64;
    let mut digits = 0;
    while let Some(&byte) = line.get(digits) {
        let value = match byte {
            b'0'..=b'9' => byte - b'0',
            b'a'..=b'f' => byte - b'a' + 10,
            b'A'..=b'F' => byte - b'A' + 10,
            _ => break,
        };
        size = size * 16 + u64::from(value);
        if size >= 1 << 53 { return Err(ChunkError::Overflow); }
        digits += 1;
    }
    if digits == 0 { return Err(ChunkError::Size); }
    let rest = &line[digits..];
    if let Some(first) = rest.iter().position(|&b| !matches!(b, b' ' | b'\t')) {
        if rest[first] != b';' { return Err(ChunkError::Size); }
        if rest[first..].contains(&b'\r') { return Err(ChunkError::LineEnd); }
    }
    Ok(Some((lf + 1, size)))
}

fn parse_chunk(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let start = usize::try_from(int_arg(rt, arg(args, 1), "start")?).unwrap_or(0);
    let end = usize::try_from(int_arg(rt, arg(args, 2), "end")?).unwrap_or(0);
    buffers::with_source(rt, arg(args, 0), |rt, bytes| {
        let end = end.min(bytes.len());
        match chunk_line(&bytes[start.min(end)..end]) {
            Ok(Some((offset, size))) => list::from_slice(rt, &[int_value((start + offset) as i64), int_value(size as i64)]),
            Ok(None) => Ok(int_value(0)),
            Err(error) => Ok(int_value(-(error as i64))),
        }
    })
}

value_entry!(parse_chunk_entry, parse_chunk, a, b, c);
static PARSE_CHUNK_SIG: NativeSig = value_sig(parse_chunk_entry as *const (), V3);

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
    positional("listen", 4, listen).with_sig(&LISTEN_SIG),
    positional("listenUnix", 2, listen_unix).with_sig(&LISTEN_UNIX_SIG),
    positional("accept", 1, accept).with_sig(&ACCEPT_SIG),
    positional("connect", 2, connect).with_sig(&CONNECT_SIG),
    positional("connectUnix", 1, connect_unix).with_sig(&CONNECT_UNIX_SIG),
    positional("socketError", 1, socket_error).with_sig(&SOCKET_ERROR_SIG),
    positional("localAddress", 1, local_address).with_sig(&LOCAL_ADDRESS_SIG),
    positional("remoteAddress", 1, remote_address).with_sig(&REMOTE_ADDRESS_SIG),
    positional("setNoDelay", 2, set_no_delay).with_sig(&NO_DELAY_SIG),
    positional("setKeepAlive", 3, set_keep_alive).with_sig(&KEEP_ALIVE_SIG),
    positional("readInto", 4, read_into).with_sig(&READ_INTO_SIG),
    positional("send", 3, send).with_sig(&SEND_SIG),
    positional("sendStr", 3, send_str).with_sig(&SEND_STR_SIG),
    positional("lookup", 3, lookup).with_sig(&LOOKUP_SIG),
    positional("aiFlags", 0, ai_flags).with_sig(&AI_FLAGS_SIG),
    positional("isHttpToken", 1, http_token).with_sig(&HTTP_TOKEN_SIG),
    positional("hasInvalidHeaderChar", 1, invalid_http_value).with_sig(&HTTP_VALUE_SIG),
    positional("lowerHttpHeader", 1, lower_http_header).with_sig(&LOWER_HTTP_HEADER_SIG),
    positional("simpleHttpUrl", 1, simple_http_url).with_sig(&SIMPLE_HTTP_URL_SIG),
    positional("parseHead", 5, parse_head_native).with_sig(&PARSE_HEAD_SIG),
    positional("parseChunk", 3, parse_chunk).with_sig(&PARSE_CHUNK_SIG),
];

/// The `internal:net` module object, built once per interpreter.
///
/// # Errors
/// Allocation failures.
pub(super) fn net_module(vm: &mut VmThread) -> PyResult<Value> {
    module(vm, &NET_MODULE, NET_FUNCTIONS)
}

#[cfg(test)]
mod tests {
    use super::{ChunkError, HeadError, chunk_line, is_text, is_token, parse_head, simple_http_url_parts};

    fn text<'a>(bytes: &'a [u8], range: (usize, usize)) -> &'a [u8] {
        &bytes[range.0..range.1]
    }

    #[test]
    fn request_heads() {
        let bytes = b"\r\nPOST /a?b=1 HTTP/1.1\r\nHost: x\r\nContent-Type:  text/plain \r\n\r\nbody";
        let head = parse_head(bytes, false, 16384).expect("valid").expect("complete");
        assert_eq!(text(bytes, head.first), b"POST");
        assert_eq!(text(bytes, head.second), b"/a?b=1");
        assert_eq!((head.major, head.minor), (1, 1));
        assert_eq!(head.fields().count(), 2);
        let &(name, value) = head.fields().nth(1).expect("content type");
        assert_eq!(text(bytes, name), b"Content-Type");
        assert_eq!(text(bytes, value), b"text/plain");
        assert_eq!(&bytes[head.body..], b"body");
        assert_eq!(parse_head(b"GET / HTTP/1.1\r\nHost: x\r\n", false, 16384), Ok(None));
        assert_eq!(parse_head(b"GET / HTTP/1.0\nA: b\n\n", false, 16384).expect("bare LF").expect("complete").minor, 0);
    }

    #[test]
    fn chunk_lengths_and_incomplete_extensions() {
        assert_eq!(chunk_line(b"A ;ext=val\r"), Ok(None));
        assert_eq!(chunk_line(b"A ;ext=val\r\nbody"), Ok(Some((12, 10))));
        assert_eq!(chunk_line(b"1fffffffffffff\n"), Ok(Some((15, (1 << 53) - 1))));
        assert_eq!(chunk_line(b"20000000000000\n"), Err(ChunkError::Overflow));
        assert_eq!(chunk_line(b"f x\n"), Err(ChunkError::Size));
        assert_eq!(chunk_line(b"f;foo\rbar\n"), Err(ChunkError::LineEnd));
    }

    #[test]
    fn header_fields_spill_without_reordering() {
        let bytes = b"GET / HTTP/1.1\r\nX: 1\r\nX: 2\r\nX: 3\r\nX: 4\r\nX: 5\r\n\r\n";
        let head = parse_head(bytes, false, 16384).expect("valid").expect("complete");
        let values: Vec<_> = head.fields().map(|&(_, value)| text(bytes, value)[0]).collect();
        assert_eq!(values.as_slice(), b"12345");
    }

    #[test]
    fn header_byte_classes() {
        for b in 0_u8..=255 {
            assert_eq!(is_token(b), b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b));
            assert_eq!(is_text(b), b == b'\t' || (b >= 0x20 && b != 0x7f));
        }
    }

    #[test]
    fn simple_http_urls() {
        assert_eq!(simple_http_url_parts(b"http://localhost:1234/"), Some((16, 21, 1234)));
        assert_eq!(simple_http_url_parts(b"http://127.0.0.1:0/a-b"), Some((16, 18, 0)));
        for url in [
            "http://localhost:80/",
            "http://localhost:00081/",
            "http://localhost:65536/",
            "http://LOCALHOST:81/",
            "http://[::1]:81/",
            "http://0x7f.1:81/",
            "http://xn--invalid:81/",
            "http://user@localhost:81/",
            "http://localhost:81/a/../b",
            "http://localhost:81/a%20b",
            "http://localhost:81/?query",
            "http://localhost:81/#fragment",
            "http://localhost:81/é",
        ] {
            assert_eq!(simple_http_url_parts(url.as_bytes()), None, "{url}");
        }
    }

    #[test]
    fn response_heads() {
        let bytes = b"HTTP/1.1 404 Not Found\r\nX: 1\r\n\r\n";
        let head = parse_head(bytes, true, 16384).expect("valid").expect("complete");
        assert_eq!(head.status, 404);
        assert_eq!(text(bytes, head.first), b"Not Found");
        let bare = parse_head(b"HTTP/1.1 200\r\n\r\n", true, 16384).expect("valid").expect("complete");
        assert_eq!((bare.status, bare.first.0, bare.first.1), (200, 12, 12));
    }

    #[test]
    fn malformed_heads() {
        assert_eq!(parse_head(b"G(T / HTTP/1.1\r\n\r\n", false, 100), Err(HeadError::Method));
        assert_eq!(parse_head(b"GET / HTTP/2\r\n\r\n", false, 100), Err(HeadError::Version));
        assert_eq!(parse_head(b"GET / HTTP/1.1\r\nBad Name: x\r\n\r\n", false, 100), Err(HeadError::HeaderToken));
        assert_eq!(parse_head(b"GET / HTTP/1.1\r\nA: b\r\n folded\r\n\r\n", false, 100), Err(HeadError::HeaderToken));
        assert_eq!(parse_head(b"GET / HTTP/1.1\r\nA: b\x01c\r\n\r\n", false, 100), Err(HeadError::HeaderValue));
        assert_eq!(parse_head(b"HTTP/1.1 2x0 OK\r\n\r\n", true, 100), Err(HeadError::Status));
        assert_eq!(parse_head(&[b'a'; 200], false, 100), Err(HeadError::Overflow));
        assert_eq!(parse_head(b"GET / HTTP/1.1\r\nA: b\rc\r\n\r\n", false, 100), Err(HeadError::LineEnd));
    }
}
