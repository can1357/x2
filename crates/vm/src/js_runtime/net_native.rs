//! `internal:net`: the socket natives behind `node:net` (`node::net`), `node:dns`, `node:http`
//! and `Bun.serve` (`lib/ts/node/{dns,http}.ts`, `lib/ts/internal/bun/serve.ts`), on the host
//! reactor of ADR 0185.
//!
//! Sockets are created non-blocking and close-on-exec (and, on macOS, without `SIGPIPE`).
//! `node::net` calls the socket functions here directly; failures come back as errnos for it
//! to turn into Node's errors. The JS functions:
//!
//! | Function | Result |
//! |---|---|
//! | `listen(address, port, backlog, ipv6Only)` | a listening socket bound to a numeric address |
//! | `listenUnix(path, backlog)` | a listening Unix-domain socket |
//! | `lookup(host, family, flags)` | `getaddrinfo`: `[[address, family], …]` in resolver order, or an error code (`ENOTFOUND`, `EAI_AGAIN`, …) |
//! | `aiFlags()` | `[AI_ADDRCONFIG, AI_V4MAPPED, AI_ALL]` |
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
use objects::{Gc, MethodDef, NativeSig, PyResult, Rt, SigArg};
use objects::string::Str;

use super::spawn_native::{V2, V3, errno, int_arg, module, positional, string_arg, value_entry, value_sig};
use super::{arg, int_value, new_str, rust_text, type_error, vm_of};
use crate::VmThread;
use crate::registry::StateKey;

static NET_MODULE: StateKey = StateKey::new("js.internal_net");

const V4: &[SigArg] = &[SigArg::Value; 4];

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
    if bytes.len() > sun.sun_path.len() {
        return None;
    }
    sun.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (slot, &byte) in sun.sun_path.iter_mut().zip(bytes) {
        *slot = byte as libc::c_char;
    }
    // A path filling `sun_path` goes without its terminator, as libuv passes it.
    let length = mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + usize::from(bytes.len() < sun.sun_path.len());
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

/// Binds and listens on a fresh socket for `sockaddr`: the descriptor, or `-errno`.
/// `reuse_port` is libuv's `UV_TCP_REUSEPORT` (`ENOTSUP` where the kernel cannot balance).
pub(super) fn bind_listen(family: c_int, sockaddr: &libc::sockaddr_storage, length: libc::socklen_t, backlog: c_int, ipv6_only: bool, reuse_port: bool) -> c_int {
    let fd = stream_socket(family);
    if fd < 0 {
        return fd;
    }
    if family != libc::AF_UNIX {
        // libuv sets SO_REUSEADDR on every TCP listener on Unix.
        set_flag(fd, libc::SOL_SOCKET, libc::SO_REUSEADDR, 1);
    }
    if reuse_port {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let done = set_flag(fd, libc::SOL_SOCKET, libc::SO_REUSEPORT, 1);
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        let done = -libc::ENOTSUP;
        if done < 0 {
            return discard(fd, -done);
        }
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

/// The family and kernel address of a numeric IP and port, or `None` for text that is not one.
pub(super) fn ip_sockaddr(address: &str, port: u16) -> Option<(c_int, libc::sockaddr_storage, libc::socklen_t)> {
    let (ip, scope) = parse_ip(address)?;
    let (sockaddr, length) = inet_sockaddr(ip, scope, port);
    Some((if ip.is_ipv4() { libc::AF_INET } else { libc::AF_INET6 }, sockaddr, length))
}

/// The kernel address of a Unix-domain path, or `None` when it does not fit.
pub(super) fn path_sockaddr(path: &str) -> Option<(libc::sockaddr_storage, libc::socklen_t)> {
    unix_sockaddr(&CString::new(path).ok()?)
}

/// `listen(address, port, backlog, ipv6Only)`.
fn listen(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let address = text_arg(rt, arg(args, 0), "address")?;
    let port = port_arg(rt, arg(args, 1))?;
    let backlog = int_arg(rt, arg(args, 2), "backlog")?;
    let ipv6_only = arg(args, 3) == Value::TRUE;
    let Some((family, sockaddr, length)) = ip_sockaddr(&address, port) else { return Ok(int_value(-i64::from(libc::EINVAL))) };
    Ok(int_value(i64::from(bind_listen(family, &sockaddr, length, backlog, ipv6_only, false))))
}

value_entry!(listen_entry, listen, a, b, c, d);
static LISTEN_SIG: NativeSig = value_sig(listen_entry as *const (), V4);

/// `listenUnix(path, backlog)`.
fn listen_unix(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let path = string_arg(rt, arg(args, 0), "path")?;
    let backlog = int_arg(rt, arg(args, 1), "backlog")?;
    let Some((sockaddr, length)) = unix_sockaddr(&path) else { return Ok(int_value(-i64::from(libc::ENAMETOOLONG))) };
    Ok(int_value(i64::from(bind_listen(libc::AF_UNIX, &sockaddr, length, backlog, false, false))))
}

value_entry!(listen_unix_entry, listen_unix, a, b);
static LISTEN_UNIX_SIG: NativeSig = value_sig(listen_unix_entry as *const (), V2);

/// Accepts a pending connection of the listening socket `fd`: a non-blocking, close-on-exec
/// descriptor, or `-errno` (`-EAGAIN` when none is pending).
pub(super) fn accept(fd: c_int) -> c_int {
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

/// How starting a connection failed.
#[derive(Clone, Copy)]
pub(super) enum ConnectFailure {
    /// The kernel refused at once (or the address is unusable): the errno.
    Now(c_int),
    /// The peer refused at once; libuv reports this from the event loop, as it would an
    /// asynchronous refusal (`delayed_error`).
    Later(c_int),
}

/// A fresh stream socket of `family`, bound to `local` when given: the descriptor or the
/// errno.
pub(super) fn bound_socket(family: c_int, local: Option<(&libc::sockaddr_storage, libc::socklen_t)>) -> Result<c_int, c_int> {
    let fd = stream_socket(family);
    if fd < 0 {
        return Err(-fd);
    }
    if let Some((local, length)) = local {
        set_flag(fd, libc::SOL_SOCKET, libc::SO_REUSEADDR, 1);
        // SAFETY: a live address of `length` bytes.
        if unsafe { libc::bind(fd, (&raw const *local).cast(), length) } < 0 {
            return Err(-discard(fd, errno()));
        }
    }
    Ok(fd)
}

/// Starts connecting the fresh socket `fd` to `sockaddr`; it reports writable once the
/// connection settles, and [`socket_error`] then tells how. `fd` is closed on failure.
pub(super) fn connect_fd(fd: c_int, sockaddr: &libc::sockaddr_storage, length: libc::socklen_t) -> Result<(), ConnectFailure> {
    // SAFETY: a live address of `length` bytes.
    if unsafe { libc::connect(fd, (&raw const *sockaddr).cast(), length) } == 0 {
        return Ok(());
    }
    match errno() {
        // An interrupted connect goes on asynchronously, as one in progress does.
        libc::EINTR | libc::EINPROGRESS => Ok(()),
        libc::ECONNREFUSED => Err(ConnectFailure::Later(-discard(fd, libc::ECONNREFUSED))),
        error => Err(ConnectFailure::Now(-discard(fd, error))),
    }
}

/// How the connection of `fd` settled: `0` or the pending errno (`SO_ERROR`).
pub(super) fn socket_error(fd: c_int) -> c_int {
    let mut error: c_int = 0;
    let mut length = mem::size_of::<c_int>() as libc::socklen_t;
    // SAFETY: a live int and its length.
    if unsafe { libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_ERROR, (&raw mut error).cast(), &raw mut length) } < 0 {
        return errno();
    }
    error
}

/// `(address, port, family)` of `fd`'s local (`peer` false) or remote end (family 4 or 6;
/// a Unix socket: `(path, 0, 0)`), or the errno.
pub(super) fn endpoint(fd: c_int, peer: bool) -> Result<(String, u16, u8), c_int> {
    // SAFETY: an all-zero sockaddr_storage is a valid value.
    let mut storage: libc::sockaddr_storage = unsafe { mem::zeroed() };
    let mut length = mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
    let address = (&raw mut storage).cast::<libc::sockaddr>();
    // SAFETY: a live address buffer and its length.
    let done = unsafe { if peer { libc::getpeername(fd, address, &raw mut length) } else { libc::getsockname(fd, address, &raw mut length) } };
    if done < 0 {
        return Err(errno());
    }
    decode_sockaddr(&storage, length).ok_or(libc::EAFNOSUPPORT)
}

/// Turns Nagle's algorithm off (`on`) or back on: `0` or `-errno`.
pub(super) fn set_no_delay(fd: c_int, on: bool) -> c_int {
    set_flag(fd, libc::IPPROTO_TCP, libc::TCP_NODELAY, c_int::from(on))
}

/// The `SO_TYPE` of the socket `fd` (`SOCK_STREAM`, `SOCK_DGRAM`, ...), or -1.
pub(super) fn socket_type(fd: c_int) -> c_int {
    let mut kind: c_int = -1;
    let mut length = mem::size_of::<c_int>() as libc::socklen_t;
    // SAFETY: a live int option buffer.
    if unsafe { libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_TYPE, (&raw mut kind).cast(), &raw mut length) } < 0 {
        return -1;
    }
    kind
}

/// Sets the type of service of `fd` (`IP_TOS`, else `IPV6_TCLASS`), as Node's
/// `TCPWrap::SetTypeOfService`: 0 or `-errno`.
pub(super) fn set_type_of_service(fd: c_int, tos: c_int) -> c_int {
    let v4 = set_flag(fd, libc::IPPROTO_IP, libc::IP_TOS, tos);
    if v4 == 0 || set_flag(fd, libc::IPPROTO_IPV6, libc::IPV6_TCLASS, tos) == 0 {
        return 0;
    }
    v4
}

/// The type of service of `fd` (`IP_TOS`, else `IPV6_TCLASS`), or `-errno`.
pub(super) fn type_of_service(fd: c_int) -> c_int {
    let read = |level: c_int, option: c_int| {
        let mut value: c_int = 0;
        let mut length = mem::size_of::<c_int>() as libc::socklen_t;
        // SAFETY: a live int option on a caller-owned socket.
        let done = unsafe { libc::getsockopt(fd, level, option, (&raw mut value).cast(), &raw mut length) };
        if done < 0 { -errno() } else { value }
    };
    let v4 = read(libc::IPPROTO_IP, libc::IP_TOS);
    if v4 >= 0 {
        return v4;
    }
    let v6 = read(libc::IPPROTO_IPV6, libc::IPV6_TCLASS);
    if v6 >= 0 { v6 } else { v4 }
}

/// Turns TCP keep-alive on or off, probing after `seconds` idle when positive: `0` or `-errno`.
pub(super) fn set_keep_alive(fd: c_int, on: bool, seconds: c_int) -> c_int {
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

/// Makes the next `close` of `fd` reset the connection (`SO_LINGER` with a zero timeout).
pub(super) fn set_reset_on_close(fd: c_int) -> c_int {
    let linger = libc::linger { l_onoff: 1, l_linger: 0 };
    // SAFETY: a live `linger` and its size.
    let done = unsafe { libc::setsockopt(fd, libc::SOL_SOCKET, libc::SO_LINGER, (&raw const linger).cast(), mem::size_of::<libc::linger>() as libc::socklen_t) };
    if done < 0 { -errno() } else { 0 }
}

/// Reads into `span`, retrying on `EINTR`: the count (`0` at end of file) or `-errno`.
pub(super) fn read_some(fd: c_int, span: &mut [u8]) -> i64 {
    if span.is_empty() {
        return -i64::from(libc::EINVAL);
    }
    loop {
        // SAFETY: reads into a live, writable span.
        let got = unsafe { libc::read(fd, span.as_mut_ptr().cast(), span.len()) };
        if got >= 0 {
            return got as i64;
        }
        let error = errno();
        if error != libc::EINTR {
            return -i64::from(error);
        }
    }
}

/// Writes `rest` to the socket `fd` without `SIGPIPE`: the bytes written or `-errno`.
pub(super) fn send_bytes(fd: c_int, rest: &[u8]) -> i64 {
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
    positional("lookup", 3, lookup).with_sig(&LOOKUP_SIG),
    positional("aiFlags", 0, ai_flags).with_sig(&AI_FLAGS_SIG),
];

/// The `internal:net` module object, built once per interpreter.
///
/// # Errors
/// Allocation failures.
pub(super) fn net_module(vm: &mut VmThread) -> PyResult<Value> {
    module(vm, &NET_MODULE, NET_FUNCTIONS)
}
