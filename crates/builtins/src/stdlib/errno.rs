//! Platform errno constants and CPython's canonical symbolic names.

use abi::Value;
use objects::{Gc, PyResult, dict, int, string};
use vm::VmThread;

/// Creates the native `errno` module with the host's error symbols and aliases.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    let module = crate::module::new(vm, "errno")?;
    let doc = string::from_str(
        &mut vm.rt,
        "This module makes available standard errno system symbols.\n\nThe value of each symbol is the corresponding integer value,\ne.g., on most systems, errno.ENOENT equals the integer 2.\n\nThe dictionary errno.errorcode maps numeric codes to symbol names,\ne.g., errno.errorcode[2] could be the string 'ENOENT'.\n\nSymbols that are not relevant to the underlying system are not defined.\n\nTo map error codes to error messages, use the function os.strerror(),\ne.g. os.strerror(2) could return 'No such file or directory'.",
    )?;
    crate::module::add(vm, module, "__doc__", doc)?;
    let mapping = dict::new(&mut vm.rt)?;
    let dictionary = Gc::<dict::Dict>::exact(mapping).expect("dict");
    crate::module::add(vm, module, "errorcode", mapping)?;
    for &(name, number) in CONSTANTS {
        let code = int::from_i64(&mut vm.rt, i64::from(number))?;
        let symbol = string::from_str(&mut vm.rt, name)?;
        crate::module::add(vm, module, name, code)?;
        dict::setitem(&mut vm.rt, dictionary, code, symbol)?;
    }
    Ok(module)
}

// CPython 3.14.6 Modules/errnomodule.c insertion order. The last alias wins:
// EAGAIN over EWOULDBLOCK, and on Linux EDEADLOCK/ENOTSUP over EDEADLK/EOPNOTSUPP.
static CONSTANTS: &[(&str, libc::c_int)] = &[
    ("ENODEV", libc::ENODEV),
    #[cfg(target_os = "linux")]
    ("ENOCSI", libc::ENOCSI),
    ("EHOSTUNREACH", libc::EHOSTUNREACH),
    ("ENOMSG", libc::ENOMSG),
    #[cfg(target_os = "linux")]
    ("EUCLEAN", libc::EUCLEAN),
    #[cfg(target_os = "linux")]
    ("EL2NSYNC", libc::EL2NSYNC),
    #[cfg(target_os = "linux")]
    ("EL2HLT", libc::EL2HLT),
    ("ENODATA", libc::ENODATA),
    ("ENOTBLK", libc::ENOTBLK),
    ("ENOSYS", libc::ENOSYS),
    ("EPIPE", libc::EPIPE),
    ("EINVAL", libc::EINVAL),
    ("EOVERFLOW", libc::EOVERFLOW),
    #[cfg(target_os = "linux")]
    ("EADV", libc::EADV),
    ("EINTR", libc::EINTR),
    ("EUSERS", libc::EUSERS),
    ("ENOTEMPTY", libc::ENOTEMPTY),
    ("ENOBUFS", libc::ENOBUFS),
    ("EPROTO", libc::EPROTO),
    ("EREMOTE", libc::EREMOTE),
    #[cfg(target_os = "linux")]
    ("ENAVAIL", libc::ENAVAIL),
    ("ECHILD", libc::ECHILD),
    ("ELOOP", libc::ELOOP),
    ("EXDEV", libc::EXDEV),
    ("E2BIG", libc::E2BIG),
    ("ESRCH", libc::ESRCH),
    ("EMSGSIZE", libc::EMSGSIZE),
    ("EAFNOSUPPORT", libc::EAFNOSUPPORT),
    #[cfg(target_os = "linux")]
    ("EBADR", libc::EBADR),
    ("EHOSTDOWN", libc::EHOSTDOWN),
    ("EPFNOSUPPORT", libc::EPFNOSUPPORT),
    ("ENOPROTOOPT", libc::ENOPROTOOPT),
    ("EBUSY", libc::EBUSY),
    ("EWOULDBLOCK", libc::EWOULDBLOCK),
    #[cfg(target_os = "linux")]
    ("EBADFD", libc::EBADFD),
    #[cfg(target_os = "linux")]
    ("EDOTDOT", libc::EDOTDOT),
    ("EISCONN", libc::EISCONN),
    #[cfg(target_os = "linux")]
    ("ENOANO", libc::ENOANO),
    ("ESHUTDOWN", libc::ESHUTDOWN),
    #[cfg(target_os = "linux")]
    ("ECHRNG", libc::ECHRNG),
    #[cfg(target_os = "linux")]
    ("ELIBBAD", libc::ELIBBAD),
    #[cfg(target_os = "linux")]
    ("ENONET", libc::ENONET),
    #[cfg(target_os = "linux")]
    ("EBADE", libc::EBADE),
    ("EBADF", libc::EBADF),
    ("EMULTIHOP", libc::EMULTIHOP),
    ("EIO", libc::EIO),
    #[cfg(target_os = "linux")]
    ("EUNATCH", libc::EUNATCH),
    ("EPROTOTYPE", libc::EPROTOTYPE),
    ("ENOSPC", libc::ENOSPC),
    ("ENOEXEC", libc::ENOEXEC),
    ("EALREADY", libc::EALREADY),
    ("ENETDOWN", libc::ENETDOWN),
    #[cfg(target_os = "linux")]
    ("ENOTNAM", libc::ENOTNAM),
    ("EACCES", libc::EACCES),
    #[cfg(target_os = "linux")]
    ("ELNRNG", libc::ELNRNG),
    ("EILSEQ", libc::EILSEQ),
    ("ENOTDIR", libc::ENOTDIR),
    #[cfg(target_os = "linux")]
    ("ENOTUNIQ", libc::ENOTUNIQ),
    ("EPERM", libc::EPERM),
    ("EDOM", libc::EDOM),
    #[cfg(target_os = "linux")]
    ("EXFULL", libc::EXFULL),
    ("ECONNREFUSED", libc::ECONNREFUSED),
    ("EISDIR", libc::EISDIR),
    ("EPROTONOSUPPORT", libc::EPROTONOSUPPORT),
    ("EROFS", libc::EROFS),
    ("EADDRNOTAVAIL", libc::EADDRNOTAVAIL),
    ("EIDRM", libc::EIDRM),
    #[cfg(target_os = "linux")]
    ("ECOMM", libc::ECOMM),
    #[cfg(target_os = "linux")]
    ("ESRMNT", libc::ESRMNT),
    #[cfg(target_os = "linux")]
    ("EREMOTEIO", libc::EREMOTEIO),
    #[cfg(target_os = "linux")]
    ("EL3RST", libc::EL3RST),
    ("EBADMSG", libc::EBADMSG),
    ("ENFILE", libc::ENFILE),
    #[cfg(target_os = "linux")]
    ("ELIBMAX", libc::ELIBMAX),
    ("ESPIPE", libc::ESPIPE),
    ("ENOLINK", libc::ENOLINK),
    ("ENETRESET", libc::ENETRESET),
    ("ETIMEDOUT", libc::ETIMEDOUT),
    ("ENOENT", libc::ENOENT),
    ("EEXIST", libc::EEXIST),
    ("EDQUOT", libc::EDQUOT),
    ("ENOSTR", libc::ENOSTR),
    #[cfg(target_os = "linux")]
    ("EBADSLT", libc::EBADSLT),
    #[cfg(target_os = "linux")]
    ("EBADRQC", libc::EBADRQC),
    #[cfg(target_os = "linux")]
    ("ELIBACC", libc::ELIBACC),
    ("EFAULT", libc::EFAULT),
    ("EFBIG", libc::EFBIG),
    ("EDEADLK", libc::EDEADLK),
    ("ENOTCONN", libc::ENOTCONN),
    ("EDESTADDRREQ", libc::EDESTADDRREQ),
    #[cfg(target_os = "linux")]
    ("ELIBSCN", libc::ELIBSCN),
    ("ENOLCK", libc::ENOLCK),
    #[cfg(target_os = "linux")]
    ("EISNAM", libc::EISNAM),
    ("ECONNABORTED", libc::ECONNABORTED),
    ("ENETUNREACH", libc::ENETUNREACH),
    ("ESTALE", libc::ESTALE),
    ("ENOSR", libc::ENOSR),
    ("ENOMEM", libc::ENOMEM),
    ("ENOTSOCK", libc::ENOTSOCK),
    #[cfg(target_os = "linux")]
    ("ESTRPIPE", libc::ESTRPIPE),
    ("EMLINK", libc::EMLINK),
    ("ERANGE", libc::ERANGE),
    #[cfg(target_os = "linux")]
    ("ELIBEXEC", libc::ELIBEXEC),
    #[cfg(target_os = "linux")]
    ("EL3HLT", libc::EL3HLT),
    ("ECONNRESET", libc::ECONNRESET),
    ("EADDRINUSE", libc::EADDRINUSE),
    ("EOPNOTSUPP", libc::EOPNOTSUPP),
    #[cfg(target_os = "linux")]
    ("EREMCHG", libc::EREMCHG),
    ("EAGAIN", libc::EAGAIN),
    ("ENAMETOOLONG", libc::ENAMETOOLONG),
    ("ENOTTY", libc::ENOTTY),
    #[cfg(target_os = "linux")]
    ("ERESTART", libc::ERESTART),
    ("ESOCKTNOSUPPORT", libc::ESOCKTNOSUPPORT),
    ("ETIME", libc::ETIME),
    #[cfg(target_os = "linux")]
    ("EBFONT", libc::EBFONT),
    #[cfg(target_os = "linux")]
    ("EDEADLOCK", libc::EDEADLOCK),
    ("ETOOMANYREFS", libc::ETOOMANYREFS),
    ("EMFILE", libc::EMFILE),
    ("ETXTBSY", libc::ETXTBSY),
    ("EINPROGRESS", libc::EINPROGRESS),
    ("ENXIO", libc::ENXIO),
    #[cfg(target_os = "linux")]
    ("ENOPKG", libc::ENOPKG),
    #[cfg(target_os = "linux")]
    ("ENOMEDIUM", libc::ENOMEDIUM),
    #[cfg(target_os = "linux")]
    ("EMEDIUMTYPE", libc::EMEDIUMTYPE),
    ("ECANCELED", libc::ECANCELED),
    #[cfg(target_os = "linux")]
    ("ENOKEY", libc::ENOKEY),
    #[cfg(target_os = "linux")]
    ("EHWPOISON", libc::EHWPOISON),
    #[cfg(target_os = "linux")]
    ("EKEYEXPIRED", libc::EKEYEXPIRED),
    #[cfg(target_os = "linux")]
    ("EKEYREVOKED", libc::EKEYREVOKED),
    #[cfg(target_os = "linux")]
    ("EKEYREJECTED", libc::EKEYREJECTED),
    ("EOWNERDEAD", libc::EOWNERDEAD),
    ("ENOTRECOVERABLE", libc::ENOTRECOVERABLE),
    #[cfg(target_os = "linux")]
    ("ERFKILL", libc::ERFKILL),
    ("ENOTSUP", libc::ENOTSUP),
    #[cfg(target_os = "macos")]
    ("EAUTH", libc::EAUTH),
    #[cfg(target_os = "macos")]
    ("EBADARCH", libc::EBADARCH),
    #[cfg(target_os = "macos")]
    ("EBADEXEC", libc::EBADEXEC),
    #[cfg(target_os = "macos")]
    ("EBADMACHO", libc::EBADMACHO),
    #[cfg(target_os = "macos")]
    ("EBADRPC", libc::EBADRPC),
    #[cfg(target_os = "macos")]
    ("EDEVERR", libc::EDEVERR),
    #[cfg(target_os = "macos")]
    ("EFTYPE", libc::EFTYPE),
    #[cfg(target_os = "macos")]
    ("ENEEDAUTH", libc::ENEEDAUTH),
    #[cfg(target_os = "macos")]
    ("ENOATTR", libc::ENOATTR),
    #[cfg(target_os = "macos")]
    ("ENOPOLICY", libc::ENOPOLICY),
    #[cfg(target_os = "macos")]
    ("EPROCLIM", libc::EPROCLIM),
    #[cfg(target_os = "macos")]
    ("EPROCUNAVAIL", libc::EPROCUNAVAIL),
    #[cfg(target_os = "macos")]
    ("EPROGMISMATCH", libc::EPROGMISMATCH),
    #[cfg(target_os = "macos")]
    ("EPROGUNAVAIL", libc::EPROGUNAVAIL),
    #[cfg(target_os = "macos")]
    ("EPWROFF", libc::EPWROFF),
    #[cfg(target_os = "macos")]
    ("ERPCMISMATCH", libc::ERPCMISMATCH),
    #[cfg(target_os = "macos")]
    ("ESHLIBVERS", libc::ESHLIBVERS),
    #[cfg(target_os = "macos")]
    ("EQFULL", libc::EQFULL),
];
