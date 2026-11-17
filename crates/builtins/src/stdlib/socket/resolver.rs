//! Name services of `_socket`: `getaddrinfo`, `getnameinfo`, `gethostby*`, services, protocols.

use core::ffi::{c_char, c_int, c_void};
use core::ptr;
use std::ffi::{CStr, CString};
use std::sync::{Mutex, PoisonError};

use abi::Value;
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, bytes, int, list, string, tuple,
};

use super::address::{self, AddrInfo, Hints, SockAddr, c_text, fs_path, small};
use super::{GaiFailure, audit, bind, c_int as c_int_arg, fs_decode, gai_error, h_errno, h_error};
use crate::stdlib::release;

unsafe extern "C" {
    fn gethostbyname(name: *const c_char) -> *mut libc::hostent;
    fn gethostbyaddr(
        address: *const c_void,
        length: libc::socklen_t,
        family: c_int,
    ) -> *mut libc::hostent;
}

/// Serializes the non-reentrant `gethostbyname`/`gethostbyaddr`, whose record lives in static
/// storage until the next call (CPython's `netdb_lock`, used where `gethostbyname_r` is
/// missing).
static NETDB_LOCK: Mutex<()> = Mutex::new(());

/// A `hostent` copied out of the resolver's static storage.
struct HostRecord {
    name: CString,
    aliases: Vec<CString>,
    /// `h_addrtype`.
    family: c_int,
    /// The addresses; an `AF_INET` address fills the first 4 bytes.
    addresses: Vec<[u8; 16]>,
}

impl HostRecord {
    /// Copies the fields of `host`; addresses only for `AF_INET`/`AF_INET6` records.
    ///
    /// # Safety
    /// `host` is a record the resolver returned, and no other resolver call overwrites it
    /// during the copy.
    unsafe fn copy(host: &libc::hostent) -> Self {
        let name = if host.h_name.is_null() {
            CString::default()
        } else {
            // SAFETY: a non-null h_name is a NUL-terminated string of the record.
            unsafe { CStr::from_ptr(host.h_name) }.to_owned()
        };
        let mut aliases = Vec::new();
        let mut cursor = host.h_aliases;
        // SAFETY: h_aliases is a NULL-terminated array of NUL-terminated strings.
        while !cursor.is_null() && !unsafe { *cursor }.is_null() {
            // SAFETY: the current element is a non-null string of the array.
            aliases.push(unsafe { CStr::from_ptr(*cursor) }.to_owned());
            // SAFETY: the terminator has not been reached, so the next element exists.
            cursor = unsafe { cursor.add(1) };
        }
        let width = match host.h_addrtype {
            libc::AF_INET6 => 16,
            libc::AF_INET => 4,
            _ => 0,
        };
        let mut addresses = Vec::new();
        let mut cursor = host.h_addr_list;
        // SAFETY: h_addr_list is a NULL-terminated array of addresses of the record's type.
        while width > 0 && !cursor.is_null() && !unsafe { *cursor }.is_null() {
            let mut octets = [0_u8; 16];
            // SAFETY: an entry of an AF_INET (AF_INET6) record holds 4 (16) readable bytes.
            unsafe {
                ptr::copy_nonoverlapping((*cursor).cast::<u8>(), octets.as_mut_ptr(), width);
            };
            addresses.push(octets);
            // SAFETY: the terminator has not been reached, so the next element exists.
            cursor = unsafe { cursor.add(1) };
        }
        Self {
            name,
            aliases,
            family: host.h_addrtype,
            addresses,
        }
    }
}

/// Runs the non-reentrant resolver call `lookup` with the GIL released and [`NETDB_LOCK`]
/// held, copying its record before another lookup can overwrite it; `Err(h_errno)` when it
/// found nothing.
fn host_lookup(
    rt: &mut Rt,
    lookup: impl FnOnce() -> *mut libc::hostent + Send,
) -> Result<HostRecord, c_int> {
    release::released(rt, || {
        let netdb = NETDB_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let host = lookup();
        let record = if host.is_null() {
            Err(h_errno())
        } else {
            // SAFETY: the lock holds off every other gethostby* call until the copy is done.
            Ok(unsafe { HostRecord::copy(&*host) })
        };
        drop(netdb);
        record
    })
}

/// Converts a C string from the resolver to `str` (CPython's `PyUnicode_FromString`).
fn text(rt: &mut Rt, value: *const c_char) -> PyResult<Value> {
    // SAFETY: callers pass non-null NUL-terminated strings owned by resolver records.
    let value = unsafe { CStr::from_ptr(value) };
    string::from_str(rt, &value.to_string_lossy())
}

/// Builds `(name, aliases, addresses)` from a copied `hostent`, like CPython's
/// `gethost_common`.
fn host_record(rt: &mut Rt, host: &HostRecord, family: c_int) -> PyResult<Value> {
    if host.family != family {
        return Err(super::os_error(rt, libc::EAFNOSUPPORT));
    }
    let name = string::from_str(rt, &host.name.to_string_lossy())?;
    let aliases = list::from_slice(rt, &[])?;
    let alias_list = Gc::<list::List>::exact(aliases).expect("list");
    for alias in &host.aliases {
        let alias = string::from_str(rt, &alias.to_string_lossy())?;
        list::append(rt, alias_list, alias)?;
    }
    let addresses = list::from_slice(rt, &[])?;
    let address_list = Gc::<list::List>::exact(addresses).expect("list");
    for &octets in &host.addresses {
        let rendered = if family == libc::AF_INET6 {
            numeric(rt, &address_of_ipv6(libc::in6_addr { s6_addr: octets }))?
        } else {
            let [a, b, c, d, ..] = octets;
            string::from_str(rt, &format!("{a}.{b}.{c}.{d}"))?
        };
        list::append(rt, address_list, rendered)?;
    }
    tuple::from_slice(rt, &[name, aliases, addresses])
}

fn address_of_ipv6(binary: libc::in6_addr) -> SockAddr {
    let mut storage = SockAddr::empty();
    // SAFETY: sockaddr_storage is large and aligned enough for sockaddr_in6.
    let inet = unsafe { &mut *storage.as_mut_ptr().cast::<libc::sockaddr_in6>() };
    inet.sin6_family = libc::AF_INET6 as libc::sa_family_t;
    inet.sin6_addr = binary;
    storage.len = size_of::<libc::sockaddr_in6>() as libc::socklen_t;
    storage
}

/// The textual host of an IPv4/IPv6 address (the first item of its Python tuple).
fn numeric(rt: &mut Rt, address: &SockAddr) -> PyResult<Value> {
    let pair = address::to_python(rt, address)?;
    let pair = Gc::<tuple::Tuple>::downcast(pair).expect("inet address tuple");
    Ok(tuple::item(pair, 0))
}

fn gethostbyname_fn(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let name = address::idna_host(rt, value)?;
    audit(rt, "socket.gethostbyname", &[value])?;
    let resolved = address::resolve(rt, &name, libc::AF_INET)?;
    numeric(rt, &resolved)
}

fn gethostbyname_ex(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let name = address::idna_host(rt, value)?;
    audit(rt, "socket.gethostbyname", &[value])?;
    let resolved = address::resolve(rt, &name, libc::AF_INET)?;
    let host = host_lookup(rt, || {
        // SAFETY: name is NUL-terminated; host_lookup copies the record under the lock.
        unsafe { gethostbyname(name.as_ptr()) }
    })
    .map_err(|code| h_error(rt, code))?;
    host_record(rt, &host, resolved.family())
}

fn gethostbyaddr_fn(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let name = address::idna_host(rt, value)?;
    audit(rt, "socket.gethostbyaddr", &[value])?;
    let resolved = address::resolve(rt, &name, libc::AF_UNSPEC)?;
    let family = resolved.family();
    let host = host_lookup(rt, || {
        let (pointer, length) = if family == libc::AF_INET6 {
            // SAFETY: the family says the storage holds a sockaddr_in6.
            let inet = unsafe { &*resolved.as_ptr().cast::<libc::sockaddr_in6>() };
            ((&raw const inet.sin6_addr).cast::<c_void>(), 16)
        } else {
            // SAFETY: setipaddr resolves AF_UNSPEC only to AF_INET or AF_INET6.
            let inet = unsafe { &*resolved.as_ptr().cast::<libc::sockaddr_in>() };
            ((&raw const inet.sin_addr).cast::<c_void>(), 4)
        };
        // SAFETY: pointer addresses length bytes inside resolved, alive across the call;
        // host_lookup copies the record under the lock.
        unsafe { gethostbyaddr(pointer, length, family) }
    })
    .map_err(|code| h_error(rt, code))?;
    host_record(rt, &host, family)
}

fn gethostname(rt: &mut Rt, _: Value) -> PyResult<Value> {
    audit(rt, "socket.gethostname", &[])?;
    let mut name = [0 as c_char; 1024];
    // SAFETY: name is writable for its length less one, leaving a terminator.
    if unsafe { libc::gethostname(name.as_mut_ptr(), name.len() - 1) } < 0 {
        return Err(super::last_error(rt));
    }
    // SAFETY: the final byte stayed zero, so the buffer is NUL-terminated.
    let name = unsafe { CStr::from_ptr(name.as_ptr()) };
    fs_decode(rt, name.to_bytes())
}

fn sethostname(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let name = fs_path(rt, value)?;
    audit(rt, "socket.sethostname", &[value])?;
    let length = name.as_bytes().len();
    // SAFETY: name holds length readable bytes.
    if unsafe { libc::sethostname(name.as_ptr(), length as _) } < 0 {
        return Err(super::last_error(rt));
    }
    Ok(Value::NONE)
}

/// Converts the `host` argument of `getaddrinfo`.
fn addrinfo_host(rt: &mut Rt, value: Value) -> PyResult<Option<CString>> {
    if value.is_none() {
        return Ok(None);
    }
    let data = if let Some(text) = Gc::<string::Str>::downcast(value) {
        if string::is_ascii(text) {
            text.to_string().into_bytes()
        } else {
            let codec = string::from_str(rt, "idna")?;
            let encoded = crate::io::call_method(rt, value, "encode", &[codec])?;
            bytes::as_vec(encoded).unwrap_or_default()
        }
    } else if let Some(data) = Gc::<bytes::Bytes>::downcast(value) {
        bytes::as_bytes(&data).to_vec()
    } else {
        return Err(rt.raise(
            Exc::TypeError,
            "getaddrinfo() argument 1 must be string or None",
        ));
    };
    CString::new(data)
        .map(Some)
        .map_err(|_| rt.raise(Exc::ValueError, "embedded null character"))
}

/// Converts the `port` argument of `getaddrinfo`.
fn addrinfo_port(rt: &mut Rt, value: Value) -> PyResult<Option<CString>> {
    let data = if rt.is_exact(value, BuiltinType::Int) {
        let Some(number) = int::to_i64(value) else {
            return Err(rt.raise(
                Exc::OverflowError,
                "Python int too large to convert to C long",
            ));
        };
        number.to_string().into_bytes()
    } else if let Some(text) = Gc::<string::Str>::downcast(value) {
        string::encode(rt, text, Value::MISSING, Value::MISSING)?
    } else if let Some(data) = Gc::<bytes::Bytes>::downcast(value) {
        bytes::as_bytes(&data).to_vec()
    } else if value.is_none() {
        return Ok(None);
    } else {
        return Err(rt.raise(Exc::OSError, "Int or String expected"));
    };
    CString::new(data)
        .map(Some)
        .map_err(|_| rt.raise(Exc::ValueError, "embedded null character"))
}

fn getaddrinfo(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [host, port, family, kind, proto, flags] = bind(
        rt,
        "getaddrinfo",
        args,
        names,
        ["host", "port", "family", "type", "proto", "flags"],
        2,
    )?;
    let mut numbers = [0; 4];
    for (slot, value) in numbers.iter_mut().zip([family, kind, proto, flags]) {
        if !value.is_missing() {
            *slot = c_int_arg(rt, value)?;
        }
    }
    let [family, kind, proto, flags] = numbers;
    let host_text = addrinfo_host(rt, host)?;
    let port_text = addrinfo_port(rt, port)?;
    let audit_args = [
        host,
        port,
        small(i64::from(family)),
        small(i64::from(kind)),
        small(i64::from(proto)),
    ];
    audit(rt, "socket.getaddrinfo", &audit_args)?;
    let hints = Hints {
        family,
        socktype: kind,
        protocol: proto,
        flags,
    };
    let list = AddrInfo::lookup(rt, host_text.as_deref(), port_text.as_deref(), hints)
        .map_err(|failure| gai_error(rt, failure))?;
    let result = list::from_slice(rt, &[])?;
    let items = Gc::<list::List>::exact(result).expect("list");
    for entry in list.entries() {
        // SAFETY: getaddrinfo reports ai_addrlen readable bytes at ai_addr.
        let sockaddr = unsafe { SockAddr::copy_from(entry.ai_addr, entry.ai_addrlen) };
        let sockaddr = address::to_python(rt, &sockaddr)?;
        let canonical = if entry.ai_canonname.is_null() {
            string::from_str(rt, "")?
        } else {
            text(rt, entry.ai_canonname)?
        };
        let record = tuple::from_slice(
            rt,
            &[
                small(i64::from(entry.ai_family)),
                small(i64::from(entry.ai_socktype)),
                small(i64::from(entry.ai_protocol)),
                canonical,
                sockaddr,
            ],
        )?;
        list::append(rt, items, record)?;
    }
    Ok(result)
}

fn illegal_sockaddr(rt: &mut Rt) -> objects::Raised {
    rt.raise(Exc::TypeError, "getnameinfo(): illegal sockaddr argument")
}

fn getnameinfo(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let sockaddr = args[0];
    let flags = c_int_arg(rt, args[1])?;
    let Some(items) = Gc::<tuple::Tuple>::downcast(sockaddr) else {
        return Err(rt.raise(Exc::TypeError, "getnameinfo() argument 1 must be a tuple"));
    };
    let length = tuple::len(items);
    if !(2..=4).contains(&length) {
        return Err(illegal_sockaddr(rt));
    }
    let host = tuple::item(items, 0);
    if Gc::<string::Str>::downcast(host).is_none() {
        return Err(illegal_sockaddr(rt));
    }
    let host = c_text(rt, host, "getnameinfo", 1)?;
    let Ok(port) = c_int_arg(rt, tuple::item(items, 1)) else {
        rt.clear_exception();
        return Err(illegal_sockaddr(rt));
    };
    let flowinfo = match tuple::item_at(items, 2) {
        Some(value) => super::u32_mask(rt, value)?,
        None => 0,
    };
    let scope = match tuple::item_at(items, 3) {
        Some(value) => super::u32_mask(rt, value)?,
        None => 0,
    };
    if flowinfo > 0xfffff {
        return Err(rt.raise(
            Exc::OverflowError,
            "getnameinfo(): flowinfo must be 0-1048575.",
        ));
    }
    audit(rt, "socket.getnameinfo", &[sockaddr])?;
    let service = CString::new(port.to_string()).expect("decimal digits");
    let hints = Hints {
        family: libc::AF_UNSPEC,
        socktype: libc::SOCK_DGRAM,
        flags: libc::AI_NUMERICHOST,
        ..Hints::default()
    };
    let list = AddrInfo::lookup(rt, Some(&host), Some(&service), hints)
        .map_err(|failure| gai_error(rt, failure))?;
    let mut entries = list.entries();
    let first = entries.next().expect("getaddrinfo success has an entry");
    if entries.next().is_some() {
        return Err(rt.raise(Exc::OSError, "sockaddr resolved to multiple addresses"));
    }
    // SAFETY: getaddrinfo reports ai_addrlen readable bytes at ai_addr.
    let mut resolved = unsafe { SockAddr::copy_from(first.ai_addr, first.ai_addrlen) };
    match resolved.family() {
        libc::AF_INET if length != 2 => {
            return Err(rt.raise(Exc::OSError, "IPv4 sockaddr must be 2 tuple"));
        }
        libc::AF_INET6 => {
            // SAFETY: the family says the storage holds a sockaddr_in6.
            let inet = unsafe { &mut *resolved.as_mut_ptr().cast::<libc::sockaddr_in6>() };
            inet.sin6_flowinfo = flowinfo.to_be();
            inet.sin6_scope_id = scope;
        }
        _ => {}
    }
    let names = release::released(rt, || {
        let mut host_name = [0 as c_char; 1025];
        let mut service_name = [0 as c_char; 32];
        // SAFETY: resolved holds len bytes of address; both outputs are writable for their
        // sizes.
        let status = unsafe {
            libc::getnameinfo(
                resolved.as_ptr(),
                resolved.len,
                host_name.as_mut_ptr(),
                host_name.len() as _,
                service_name.as_mut_ptr(),
                service_name.len() as _,
                flags as _,
            )
        };
        if status == 0 {
            Ok((host_name, service_name))
        } else {
            Err(GaiFailure::new(status))
        }
    });
    let (host_name, service_name) = names.map_err(|failure| gai_error(rt, failure))?;
    let host = text(rt, host_name.as_ptr())?;
    let service = text(rt, service_name.as_ptr())?;
    tuple::from_slice(rt, &[host, service])
}

/// Converts an optional `s` protocol argument.
fn protocol(rt: &mut Rt, args: &[Value], function: &str) -> PyResult<(Option<CString>, Value)> {
    match args.get(1) {
        Some(&value) => Ok((Some(c_text(rt, value, function, 2)?), value)),
        None => Ok((None, Value::NONE)),
    }
}

fn getservbyname(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let name = c_text(rt, args[0], "getservbyname", 1)?;
    let (proto, proto_value) = protocol(rt, args, "getservbyname")?;
    audit(rt, "socket.getservbyname", &[args[0], proto_value])?;
    // SAFETY: both strings are NUL-terminated or null; the record is read before another call.
    let entry = unsafe {
        libc::getservbyname(
            name.as_ptr(),
            proto.as_deref().map_or(ptr::null(), CStr::as_ptr),
        )
    };
    if entry.is_null() {
        return Err(rt.raise(Exc::OSError, "service/proto not found"));
    }
    // SAFETY: a non-null servent is valid until the next service lookup.
    let port = unsafe { (*entry).s_port };
    Ok(small(i64::from(u16::from_be(port as u16))))
}

fn getservbyport(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let port = c_int_arg(rt, args[0])?;
    let (proto, proto_value) = protocol(rt, args, "getservbyport")?;
    let Ok(port) = u16::try_from(port) else {
        return Err(rt.raise(Exc::OverflowError, "getservbyport: port must be 0-65535."));
    };
    audit(
        rt,
        "socket.getservbyport",
        &[small(i64::from(port)), proto_value],
    )?;
    // SAFETY: the protocol is NUL-terminated or null; the record is read before another call.
    let entry = unsafe {
        libc::getservbyport(
            c_int::from(port.to_be()),
            proto.as_deref().map_or(ptr::null(), CStr::as_ptr),
        )
    };
    if entry.is_null() {
        return Err(rt.raise(Exc::OSError, "port/proto not found"));
    }
    // SAFETY: a non-null servent has a NUL-terminated name.
    text(rt, unsafe { (*entry).s_name })
}

fn getprotobyname(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let name = c_text(rt, value, "getprotobyname", 1)?;
    // SAFETY: name is NUL-terminated; the record is read before another lookup.
    let entry = unsafe { libc::getprotobyname(name.as_ptr()) };
    if entry.is_null() {
        return Err(rt.raise(Exc::OSError, "protocol not found"));
    }
    // SAFETY: a non-null protoent is valid until the next protocol lookup.
    int::from_i64(rt, i64::from(unsafe { (*entry).p_proto }))
}

pub(super) static FUNCTIONS: &[MethodDef] = &[
    MethodDef::method("gethostbyname", NativeFn::OneArg(gethostbyname_fn)),
    MethodDef::method("gethostbyname_ex", NativeFn::OneArg(gethostbyname_ex)),
    MethodDef::method("gethostbyaddr", NativeFn::OneArg(gethostbyaddr_fn)),
    MethodDef::method("gethostname", NativeFn::NoArgs(gethostname)),
    MethodDef::method("sethostname", NativeFn::OneArg(sethostname)),
    MethodDef::method("getaddrinfo", NativeFn::Keywords(getaddrinfo)),
    MethodDef::method(
        "getnameinfo",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: getnameinfo,
        },
    ),
    MethodDef::method(
        "getservbyname",
        NativeFn::Positional {
            min: 1,
            max: 2,
            f: getservbyname,
        },
    ),
    MethodDef::method(
        "getservbyport",
        NativeFn::Positional {
            min: 1,
            max: 2,
            f: getservbyport,
        },
    ),
    MethodDef::method("getprotobyname", NativeFn::OneArg(getprotobyname)),
];
