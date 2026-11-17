//! Socket addresses: Python tuples and paths to `sockaddr` and back, plus `inet_*` helpers.

use core::ffi::{c_char, c_int, c_void};
use core::{mem, ptr};
use std::ffi::{CStr, CString};

use abi::Value;
use objects::{
    Exc, Gc, MethodDef, NativeFn, PyResult, Rt, buffer, bytes, int, list, string, tuple,
};

use super::{c_int as c_int_arg, fs_decode, fs_encode, gai_error, u32_mask, unsigned};

unsafe extern "C" {
    fn inet_pton(family: c_int, source: *const c_char, destination: *mut c_void) -> c_int;
    fn inet_ntop(
        family: c_int,
        source: *const c_void,
        destination: *mut c_char,
        size: libc::socklen_t,
    ) -> *const c_char;
    fn inet_aton(text: *const c_char, address: *mut libc::in_addr) -> c_int;
}

/// A `sockaddr_storage` together with the length the kernel or the parser filled in.
pub(super) struct SockAddr {
    storage: libc::sockaddr_storage,
    pub(super) len: libc::socklen_t,
}

impl SockAddr {
    /// A zeroed buffer whose length is the full storage size, ready for `accept` and friends.
    pub(super) const fn empty() -> Self {
        Self {
            // SAFETY: sockaddr_storage is plain integers, valid when zeroed.
            storage: unsafe { mem::zeroed() },
            len: size_of::<libc::sockaddr_storage>() as libc::socklen_t,
        }
    }

    /// The address as the generic C pointer.
    pub(super) const fn as_ptr(&self) -> *const libc::sockaddr {
        (&raw const self.storage).cast()
    }

    /// The address as a writable generic C pointer.
    pub(super) const fn as_mut_ptr(&mut self) -> *mut libc::sockaddr {
        (&raw mut self.storage).cast()
    }

    /// The `sa_family` of the stored address.
    pub(super) fn family(&self) -> c_int {
        c_int::from(self.storage.ss_family)
    }

    /// Copies `length` bytes of a C address into a new buffer.
    ///
    /// # Safety
    /// `source` must be readable for `length` bytes.
    pub(super) unsafe fn copy_from(source: *const libc::sockaddr, length: libc::socklen_t) -> Self {
        let mut address = Self::empty();
        let length = (length as usize).min(size_of::<libc::sockaddr_storage>());
        // SAFETY: the caller guarantees length readable bytes, clamped to the storage size.
        unsafe {
            ptr::copy_nonoverlapping(source.cast::<u8>(), address.as_mut_ptr().cast(), length);
        };
        address.len = length as libc::socklen_t;
        address
    }

    fn ipv4(address: libc::in_addr, port: u16) -> Self {
        let mut result = Self::empty();
        // SAFETY: sockaddr_storage is large and aligned enough for sockaddr_in.
        let inet = unsafe { &mut *result.as_mut_ptr().cast::<libc::sockaddr_in>() };
        inet.sin_family = libc::AF_INET as libc::sa_family_t;
        inet.sin_port = port.to_be();
        inet.sin_addr = address;
        #[cfg(target_os = "macos")]
        {
            inet.sin_len = size_of::<libc::sockaddr_in>() as u8;
        }
        result.len = size_of::<libc::sockaddr_in>() as libc::socklen_t;
        result
    }

    fn ipv6(address: libc::in6_addr) -> Self {
        let mut result = Self::empty();
        // SAFETY: sockaddr_storage is large and aligned enough for sockaddr_in6.
        let inet = unsafe { &mut *result.as_mut_ptr().cast::<libc::sockaddr_in6>() };
        inet.sin6_family = libc::AF_INET6 as libc::sa_family_t;
        inet.sin6_addr = address;
        #[cfg(target_os = "macos")]
        {
            inet.sin6_len = size_of::<libc::sockaddr_in6>() as u8;
        }
        result.len = size_of::<libc::sockaddr_in6>() as libc::socklen_t;
        result
    }

    fn set_port(&mut self, port: u16) {
        match self.family() {
            libc::AF_INET => {
                // SAFETY: the family says the storage holds a sockaddr_in.
                unsafe { (*self.as_mut_ptr().cast::<libc::sockaddr_in>()).sin_port = port.to_be() };
            }
            libc::AF_INET6 => {
                // SAFETY: the family says the storage holds a sockaddr_in6.
                unsafe {
                    (*self.as_mut_ptr().cast::<libc::sockaddr_in6>()).sin6_port = port.to_be();
                }
            }
            _ => {}
        }
    }
}

/// Owns a `getaddrinfo` result list and frees it on drop.
pub(super) struct AddrInfo(pub(super) *mut libc::addrinfo);

impl Drop for AddrInfo {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the pointer came from a successful getaddrinfo and is freed once.
            unsafe { libc::freeaddrinfo(self.0) };
        }
    }
}

impl AddrInfo {
    /// Calls `getaddrinfo`, returning the list or the resolver status.
    pub(super) fn lookup(
        host: Option<&CStr>,
        service: Option<&CStr>,
        hints: &libc::addrinfo,
    ) -> Result<Self, c_int> {
        let mut result = ptr::null_mut();
        // SAFETY: optional C strings are NUL-terminated, hints is initialized and result is a
        // writable out-pointer; on success the list is owned by the returned guard.
        let status = unsafe {
            libc::getaddrinfo(
                host.map_or(ptr::null(), CStr::as_ptr),
                service.map_or(ptr::null(), CStr::as_ptr),
                hints,
                &raw mut result,
            )
        };
        if status == 0 {
            Ok(Self(result))
        } else {
            Err(status)
        }
    }

    /// Iterates the result entries.
    pub(super) fn entries(&self) -> impl Iterator<Item = &libc::addrinfo> {
        let mut next = self.0;
        core::iter::from_fn(move || {
            // SAFETY: entries are valid until the guard frees the list, which outlives &self.
            let entry = unsafe { next.as_ref() }?;
            next = entry.ai_next;
            Some(entry)
        })
    }
}

/// Zeroed `getaddrinfo` hints.
pub(super) const fn hints() -> libc::addrinfo {
    // SAFETY: addrinfo is integers and nullable pointers, valid when zeroed.
    unsafe { mem::zeroed() }
}

/// Converts a host argument like CPython's `idna_converter`.
pub(super) fn idna_host(rt: &mut Rt, value: Value) -> PyResult<CString> {
    let data = if let Some(text) = Gc::<string::Str>::downcast(value) {
        if string::is_ascii(text) {
            text.to_string().into_bytes()
        } else {
            let encoded = string::from_str(rt, "idna")
                .and_then(|codec| crate::io::call_method(rt, value, "encode", &[codec]));
            if let Ok(encoded) = encoded {
                bytes::as_vec(encoded).unwrap_or_default()
            } else {
                rt.clear_exception();
                return Err(rt.raise(Exc::TypeError, "encoding of hostname failed"));
            }
        }
    } else if let Some(data) = bytes::as_vec(value) {
        data
    } else {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "str, bytes or bytearray expected, not {}",
                rt.type_name(value)
            ),
        ));
    };
    CString::new(data)
        .map_err(|_| rt.raise(Exc::TypeError, "host name must not contain null character"))
}

/// Resolves a host name to one address of `family`, like CPython's `setipaddr`.
pub(super) fn resolve(rt: &mut Rt, name: &CStr, family: c_int) -> PyResult<SockAddr> {
    let text = name.to_bytes();
    if text.is_empty() {
        let mut hints = hints();
        hints.ai_family = family;
        hints.ai_socktype = libc::SOCK_DGRAM;
        hints.ai_flags = libc::AI_PASSIVE;
        let list =
            AddrInfo::lookup(None, Some(c"0"), &hints).map_err(|code| gai_error(rt, code))?;
        let mut entries = list.entries();
        let first = entries.next().expect("getaddrinfo success has an entry");
        if entries.next().is_some() {
            return Err(rt.raise(Exc::OSError, "wildcard resolved to multiple address"));
        }
        // SAFETY: getaddrinfo reports ai_addrlen readable bytes at ai_addr.
        return Ok(unsafe { SockAddr::copy_from(first.ai_addr, first.ai_addrlen) });
    }
    if text == b"<broadcast>" || text == b"255.255.255.255" {
        if family != libc::AF_INET && family != libc::AF_UNSPEC {
            return Err(rt.raise(Exc::OSError, "address family mismatched"));
        }
        return Ok(SockAddr::ipv4(
            libc::in_addr {
                s_addr: libc::INADDR_BROADCAST.to_be(),
            },
            0,
        ));
    }
    if family == libc::AF_INET || family == libc::AF_UNSPEC {
        let mut address = libc::in_addr { s_addr: 0 };
        // SAFETY: name is NUL-terminated and address is a writable in_addr.
        if unsafe { inet_pton(libc::AF_INET, name.as_ptr(), (&raw mut address).cast()) } > 0 {
            return Ok(SockAddr::ipv4(address, 0));
        }
    }
    if family == libc::AF_INET6 || family == libc::AF_UNSPEC {
        // SAFETY: in6_addr is plain bytes, valid when zeroed.
        let mut address: libc::in6_addr = unsafe { mem::zeroed() };
        // SAFETY: name is NUL-terminated and address is a writable in6_addr.
        if unsafe { inet_pton(libc::AF_INET6, name.as_ptr(), (&raw mut address).cast()) } > 0 {
            return Ok(SockAddr::ipv6(address));
        }
    }
    let mut hints = hints();
    hints.ai_family = family;
    let list = AddrInfo::lookup(Some(name), None, &hints).map_err(|code| gai_error(rt, code))?;
    let first = list
        .entries()
        .next()
        .expect("getaddrinfo success has an entry");
    // SAFETY: getaddrinfo reports ai_addrlen readable bytes at ai_addr.
    Ok(unsafe { SockAddr::copy_from(first.ai_addr, first.ai_addrlen) })
}

fn port_error(rt: &mut Rt, caller: &str) -> objects::Raised {
    rt.raise(
        Exc::OverflowError,
        format!("{caller}(): port must be 0-65535."),
    )
}

/// Parses an `i` port, replacing overflow with CPython's per-caller message.
fn port(rt: &mut Rt, value: Value, caller: &str) -> PyResult<u16> {
    let port = match c_int_arg(rt, value) {
        Ok(port) => port,
        Err(error) => {
            if rt.catch(Exc::OverflowError) {
                return Err(port_error(rt, caller));
            }
            return Err(error);
        }
    };
    u16::try_from(port).map_err(|_| port_error(rt, caller))
}

/// Converts a Python address for a socket of `family`, like CPython's `getsockaddrarg`.
pub(super) fn parse(rt: &mut Rt, family: c_int, value: Value, caller: &str) -> PyResult<SockAddr> {
    match family {
        libc::AF_UNIX => parse_unix(rt, value),
        libc::AF_INET => {
            let Some(pair) = Gc::<tuple::Tuple>::downcast(value) else {
                return Err(rt.raise(
                    Exc::TypeError,
                    format!(
                        "{caller}(): AF_INET address must be tuple, not {}",
                        rt.type_name(value)
                    ),
                ));
            };
            if tuple::len(pair) != 2 {
                return Err(rt.raise(
                    Exc::TypeError,
                    "AF_INET address must be a pair (host, port)",
                ));
            }
            let host = idna_host(rt, tuple::item(pair, 0))?;
            let port = port(rt, tuple::item(pair, 1), caller)?;
            let mut address = resolve(rt, &host, libc::AF_INET)?;
            address.set_port(port);
            Ok(address)
        }
        libc::AF_INET6 => {
            let Some(items) = Gc::<tuple::Tuple>::downcast(value) else {
                return Err(rt.raise(
                    Exc::TypeError,
                    format!(
                        "{caller}(): AF_INET6 address must be tuple, not {}",
                        rt.type_name(value)
                    ),
                ));
            };
            let length = tuple::len(items);
            if !(2..=4).contains(&length) {
                return Err(rt.raise(
                    Exc::TypeError,
                    "AF_INET6 address must be a tuple (host, port[, flowinfo[, scopeid]])",
                ));
            }
            let host = idna_host(rt, tuple::item(items, 0))?;
            let port = port(rt, tuple::item(items, 1), caller)?;
            let flowinfo = match tuple::item_at(items, 2) {
                Some(value) => u32_mask(rt, value)?,
                None => 0,
            };
            let scope = match tuple::item_at(items, 3) {
                Some(value) => u32_mask(rt, value)?,
                None => 0,
            };
            let mut address = resolve(rt, &host, libc::AF_INET6)?;
            if flowinfo > 0xfffff {
                return Err(rt.raise(
                    Exc::OverflowError,
                    format!("{caller}(): flowinfo must be 0-1048575."),
                ));
            }
            address.set_port(port);
            if address.family() == libc::AF_INET6 {
                // SAFETY: the family says the storage holds a sockaddr_in6.
                let inet = unsafe { &mut *address.as_mut_ptr().cast::<libc::sockaddr_in6>() };
                inet.sin6_flowinfo = flowinfo.to_be();
                inet.sin6_scope_id = scope;
            }
            Ok(address)
        }
        _ => Err(rt.raise(Exc::OSError, format!("{caller}(): bad family"))),
    }
}

fn parse_unix(rt: &mut Rt, value: Value) -> PyResult<SockAddr> {
    let path = match fs_encode(rt, value)? {
        Some(path) => path,
        None => buffer::to_vec(rt, value)?,
    };
    let mut address = SockAddr::empty();
    // SAFETY: sockaddr_storage is large and aligned enough for sockaddr_un.
    let unix = unsafe { &mut *address.as_mut_ptr().cast::<libc::sockaddr_un>() };
    let capacity = unix.sun_path.len();
    let abstract_name = cfg!(target_os = "linux") && path.first().is_none_or(|&byte| byte == 0);
    let length = if abstract_name {
        if path.len() > capacity {
            return Err(rt.raise(Exc::OSError, "AF_UNIX path too long"));
        }
        path.len()
    } else {
        if path.len() >= capacity {
            return Err(rt.raise(Exc::OSError, "AF_UNIX path too long"));
        }
        path.len() + 1
    };
    for (slot, &byte) in unix.sun_path.iter_mut().zip(&path) {
        *slot = byte as c_char;
    }
    unix.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let total = length + mem::offset_of!(libc::sockaddr_un, sun_path);
    #[cfg(target_os = "macos")]
    {
        unix.sun_len = total as u8;
    }
    address.len = total as libc::socklen_t;
    Ok(address)
}

/// Formats a binary IPv4 or IPv6 address with `inet_ntop`.
fn ntop(rt: &mut Rt, family: c_int, source: *const c_void) -> PyResult<Value> {
    let mut text = [0 as c_char; 64];
    // SAFETY: source points at an address of family, and text is writable for its length.
    let result = unsafe { inet_ntop(family, source, text.as_mut_ptr(), text.len() as _) };
    if result.is_null() {
        return Err(super::last_error(rt));
    }
    // SAFETY: inet_ntop NUL-terminated the text on success.
    let text = unsafe { CStr::from_ptr(text.as_ptr()) };
    string::from_str(rt, &text.to_string_lossy())
}

/// Converts a C address to Python, like CPython's `makesockaddr`.
pub(super) fn to_python(rt: &mut Rt, address: &SockAddr) -> PyResult<Value> {
    if address.len == 0 {
        return Ok(Value::NONE);
    }
    match address.family() {
        libc::AF_INET => {
            // SAFETY: the family says the storage holds a sockaddr_in.
            let inet = unsafe { &*address.as_ptr().cast::<libc::sockaddr_in>() };
            let host = ntop(rt, libc::AF_INET, (&raw const inet.sin_addr).cast())?;
            let port = small(i64::from(u16::from_be(inet.sin_port)));
            tuple::from_slice(rt, &[host, port])
        }
        libc::AF_INET6 => {
            // SAFETY: the family says the storage holds a sockaddr_in6.
            let inet = unsafe { &*address.as_ptr().cast::<libc::sockaddr_in6>() };
            let host = ntop(rt, libc::AF_INET6, (&raw const inet.sin6_addr).cast())?;
            let port = small(i64::from(u16::from_be(inet.sin6_port)));
            let flowinfo = int::from_i64(rt, i64::from(u32::from_be(inet.sin6_flowinfo)))?;
            let scope = int::from_i64(rt, i64::from(inet.sin6_scope_id))?;
            tuple::from_slice(rt, &[host, port, flowinfo, scope])
        }
        libc::AF_UNIX => {
            // SAFETY: the family says the storage holds a sockaddr_un.
            let unix = unsafe { &*address.as_ptr().cast::<libc::sockaddr_un>() };
            let offset = mem::offset_of!(libc::sockaddr_un, sun_path);
            let length = (address.len as usize)
                .saturating_sub(offset)
                .min(unix.sun_path.len());
            let path: Vec<u8> = unix.sun_path[..length].iter().map(|&c| c as u8).collect();
            if cfg!(target_os = "linux") && path.first() == Some(&0) {
                return bytes::from_bytes(rt, &path);
            }
            let end = path
                .iter()
                .position(|&byte| byte == 0)
                .unwrap_or(path.len());
            fs_decode(rt, &path[..end])
        }
        family => {
            // SAFETY: every sockaddr starts with the generic header and its sa_data bytes.
            let generic = unsafe { &*address.as_ptr() };
            let data: Vec<u8> = generic.sa_data.iter().map(|&c| c as u8).collect();
            let data = bytes::from_bytes(rt, &data)?;
            let family = small(i64::from(family));
            tuple::from_slice(rt, &[family, data])
        }
    }
}

/// Converts a `PyArg` `s` argument: a `str` without NUL characters, as UTF-8.
pub(super) fn c_text(
    rt: &mut Rt,
    value: Value,
    function: &str,
    position: usize,
) -> PyResult<CString> {
    let Some(text) = Gc::<string::Str>::downcast(value) else {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "{function}() argument {position} must be str, not {}",
                rt.type_name(value)
            ),
        ));
    };
    let text = string::encode(rt, text, Value::MISSING, Value::MISSING)?;
    CString::new(text).map_err(|_| rt.raise(Exc::ValueError, "embedded null character"))
}

fn inet_aton_fn(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let text = c_text(rt, value, "inet_aton", 1)?;
    let mut address = libc::in_addr { s_addr: 0 };
    // SAFETY: text is NUL-terminated and address is a writable in_addr.
    if unsafe { inet_aton(text.as_ptr(), &raw mut address) } == 0 {
        return Err(rt.raise(
            Exc::OSError,
            "illegal IP address string passed to inet_aton",
        ));
    }
    bytes::from_bytes(rt, &address.s_addr.to_ne_bytes())
}

fn inet_ntoa_fn(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let packed = buffer::to_vec(rt, value)?;
    let Ok(packed) = <[u8; 4]>::try_from(packed.as_slice()) else {
        return Err(rt.raise(Exc::OSError, "packed IP wrong length for inet_ntoa"));
    };
    let [a, b, c, d] = packed;
    string::from_str(rt, &format!("{a}.{b}.{c}.{d}"))
}

fn inet_pton_fn(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let family = c_int_arg(rt, args[0])?;
    let text = c_text(rt, args[1], "inet_pton", 2)?;
    let mut packed = [0_u8; 16];
    // SAFETY: text is NUL-terminated and packed holds the largest (IPv6) address.
    let result = unsafe { inet_pton(family, text.as_ptr(), packed.as_mut_ptr().cast()) };
    if result < 0 {
        return Err(super::last_error(rt));
    }
    if result == 0 {
        return Err(rt.raise(
            Exc::OSError,
            "illegal IP address string passed to inet_pton",
        ));
    }
    match family {
        libc::AF_INET => bytes::from_bytes(rt, &packed[..4]),
        libc::AF_INET6 => bytes::from_bytes(rt, &packed),
        _ => Err(rt.raise(Exc::OSError, "unknown address family")),
    }
}

fn inet_ntop_fn(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let family = c_int_arg(rt, args[0])?;
    let packed = buffer::to_vec(rt, args[1])?;
    let expected = match family {
        libc::AF_INET => 4,
        libc::AF_INET6 => 16,
        _ => {
            return Err(rt.raise(Exc::ValueError, format!("unknown address family {family}")));
        }
    };
    if packed.len() != expected {
        return Err(rt.raise(
            Exc::ValueError,
            "invalid length of packed IP address string",
        ));
    }
    ntop(rt, family, packed.as_ptr().cast())
}

/// An immediate `int` for values known to fit (ports, families, 32-bit words).
pub(super) const fn small(number: i64) -> Value {
    Value::int(number).expect("small integers are immediate")
}

fn htons(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let number = unsigned(rt, value, u64::from(u16::MAX), "uint16_t")? as u16;
    Ok(small(i64::from(number.to_be())))
}

fn htonl(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let number = unsigned(rt, value, u64::from(u32::MAX), "uint32_t")? as u32;
    Ok(small(i64::from(number.to_be())))
}

fn ntohs(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let number = unsigned(rt, value, u64::from(u16::MAX), "uint16_t")? as u16;
    Ok(small(i64::from(u16::from_be(number))))
}

fn ntohl(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let number = unsigned(rt, value, u64::from(u32::MAX), "uint32_t")? as u32;
    Ok(small(i64::from(u32::from_be(number))))
}

/// Converts a `PyUnicode_FSConverter` argument (str, bytes or `os.PathLike`) to a C string.
pub(super) fn fs_path(rt: &mut Rt, value: Value) -> PyResult<CString> {
    let path = crate::stdlib::posix::fd::path_value(rt, value)?;
    let data = match fs_encode(rt, path)? {
        Some(data) => data,
        None => bytes::as_vec(path).expect("fspath result is str or bytes"),
    };
    CString::new(data).map_err(|_| rt.raise(Exc::ValueError, "embedded null byte"))
}

fn if_nametoindex(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let name = fs_path(rt, value)?;
    // SAFETY: name is NUL-terminated.
    let index = unsafe { libc::if_nametoindex(name.as_ptr()) };
    if index == 0 {
        return Err(super::last_error(rt));
    }
    int::from_i64(rt, i64::from(index))
}

fn if_indextoname(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let index = unsigned(rt, value, u64::from(u32::MAX), "unsigned int")? as u32;
    let mut name = [0 as c_char; libc::IF_NAMESIZE + 1];
    // SAFETY: name is writable for IF_NAMESIZE bytes plus a terminator.
    if unsafe { libc::if_indextoname(index, name.as_mut_ptr()) }.is_null() {
        return Err(super::last_error(rt));
    }
    // SAFETY: if_indextoname NUL-terminated the name on success.
    let name = unsafe { CStr::from_ptr(name.as_ptr()) };
    fs_decode(rt, name.to_bytes())
}

fn if_nameindex(rt: &mut Rt, _: Value) -> PyResult<Value> {
    struct Names(*mut libc::if_nameindex);
    impl Drop for Names {
        fn drop(&mut self) {
            // SAFETY: the array came from a successful if_nameindex and is freed once.
            unsafe { libc::if_freenameindex(self.0) };
        }
    }
    // SAFETY: if_nameindex has no preconditions.
    let names = unsafe { libc::if_nameindex() };
    if names.is_null() {
        return Err(super::last_error(rt));
    }
    let names = Names(names);
    let result = list::from_slice(rt, &[])?;
    let items = Gc::<list::List>::exact(result).expect("list");
    let mut entry = names.0;
    loop {
        // SAFETY: the array is terminated by a zero index entry; entry stays in bounds.
        let current = unsafe { &*entry };
        if current.if_index == 0 && current.if_name.is_null() {
            break;
        }
        // SAFETY: a live entry's name is a NUL-terminated string owned by the array.
        let name = unsafe { CStr::from_ptr(current.if_name) };
        let name = fs_decode(rt, name.to_bytes())?;
        let index = int::from_i64(rt, i64::from(current.if_index))?;
        let pair = tuple::from_slice(rt, &[index, name])?;
        list::append(rt, items, pair)?;
        // SAFETY: the terminator has not been reached, so the next entry exists.
        entry = unsafe { entry.add(1) };
    }
    Ok(result)
}

pub(super) static FUNCTIONS: &[MethodDef] = &[
    MethodDef::method("inet_aton", NativeFn::OneArg(inet_aton_fn)).with_doc(
        "inet_aton(string) -> bytes giving packed 32-bit IP representation\n\nConvert an IP address in string format (123.45.67.89) to the 32-bit packed\nbinary format used in low-level network functions.",
    ),
    MethodDef::method("inet_ntoa", NativeFn::OneArg(inet_ntoa_fn)).with_doc(
        "inet_ntoa($module, packed_ip, /)\n--\n\nConvert an IP address from 32-bit packed binary format to string format.",
    ),
    MethodDef::method("inet_pton", NativeFn::Positional { min: 2, max: 2, f: inet_pton_fn })
        .with_doc("inet_pton(af, ip) -> packed IP address string\n\nConvert an IP address from string format to a packed string suitable\nfor use with low-level network functions."),
    MethodDef::method("inet_ntop", NativeFn::Positional { min: 2, max: 2, f: inet_ntop_fn })
        .with_doc("inet_ntop(af, packed_ip) -> string formatted IP address\n\nConvert a packed IP address of the given family to string format."),
    MethodDef::method("htons", NativeFn::OneArg(htons)).with_doc(
        "htons($module, integer, /)\n--\n\nConvert a 16-bit unsigned integer from host to network byte order.",
    ),
    MethodDef::method("htonl", NativeFn::OneArg(htonl)).with_doc(
        "htonl($module, integer, /)\n--\n\nConvert a 32-bit unsigned integer from host to network byte order.",
    ),
    MethodDef::method("ntohs", NativeFn::OneArg(ntohs)).with_doc(
        "ntohs($module, integer, /)\n--\n\nConvert a 16-bit unsigned integer from network to host byte order.",
    ),
    MethodDef::method("ntohl", NativeFn::OneArg(ntohl)).with_doc(
        "ntohl($module, integer, /)\n--\n\nConvert a 32-bit unsigned integer from network to host byte order.",
    ),
    MethodDef::method("if_nametoindex", NativeFn::OneArg(if_nametoindex)).with_doc(
        "if_nametoindex($module, oname, /)\n--\n\nReturns the interface index corresponding to the interface name if_name.",
    ),
    MethodDef::method("if_indextoname", NativeFn::OneArg(if_indextoname)).with_doc(
        "if_indextoname($module, if_index, /)\n--\n\nReturns the interface name corresponding to the interface index if_index.",
    ),
    MethodDef::method("if_nameindex", NativeFn::NoArgs(if_nameindex)).with_doc(
        "if_nameindex()\n\nReturns a list of network interface information (index, name) tuples.",
    ),
];
