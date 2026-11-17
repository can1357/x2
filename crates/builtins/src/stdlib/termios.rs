//! `termios`: POSIX terminal control (CPython's `Modules/termios.c`).

use core::ffi::{CStr, c_int, c_long};

use abi::{RootRange, Value};
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Raised, Rt, Slot, Type, TypeFlags, bytes,
    call, container, dict, int, intern, list, number, string, tuple,
};
use vm::{TypeKey, VmThread};

use super::clinic::{self, Signature};
use super::fcntl::file_descriptor;
use super::posixsubprocess::internal;

/// Registry identity of `termios.error`.
pub static ERROR_TYPE: TypeKey = TypeKey::new("termios.error");

const MODULE_DOC: &str = "This module provides an interface to the Posix calls for tty I/O control.\nFor a complete description of these calls, see the Posix or Unix manual\npages. It is only available for those Unix versions that support Posix\ntermios style tty I/O control.\n\nAll functions in this module take a file descriptor fd as their first\nargument. This can be an integer file descriptor, such as returned by\nsys.stdin.fileno(), or a file object, such as sys.stdin itself.";

static METHODS: &[MethodDef] = &[
    MethodDef::method("tcgetattr", NativeFn::OneArg(tcgetattr)).with_doc(TERMIOS_TCGETATTR_DOC),
    MethodDef::method("tcsetattr", NativeFn::Keywords(tcsetattr)).with_doc(TERMIOS_TCSETATTR_DOC),
    MethodDef::method("tcsendbreak", NativeFn::Keywords(tcsendbreak))
        .with_doc(TERMIOS_TCSENDBREAK_DOC),
    MethodDef::method("tcdrain", NativeFn::OneArg(tcdrain)).with_doc(TERMIOS_TCDRAIN_DOC),
    MethodDef::method("tcflush", NativeFn::Keywords(tcflush)).with_doc(TERMIOS_TCFLUSH_DOC),
    MethodDef::method("tcflow", NativeFn::Keywords(tcflow)).with_doc(TERMIOS_TCFLOW_DOC),
    MethodDef::method("tcgetwinsize", NativeFn::OneArg(tcgetwinsize))
        .with_doc(TERMIOS_TCGETWINSIZE_DOC),
    MethodDef::method("tcsetwinsize", NativeFn::Keywords(tcsetwinsize))
        .with_doc(TERMIOS_TCSETWINSIZE_DOC),
];

/// Creates `termios`.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    let module = crate::module::new(vm, "termios")?;
    let doc = string::from_str(&mut vm.rt, MODULE_DOC)?;
    crate::module::add(vm, module, "__doc__", doc)?;
    let error = if let Some(error) = vm.registered_type(&ERROR_TYPE) {
        error
    } else {
        let error = new_error(vm)?;
        vm.register_type(&ERROR_TYPE, error);
        error
    };
    let value = error.value(&vm.rt);
    crate::module::add(vm, module, "error", value)?;
    for &(name, number) in CONSTANTS {
        let value = int::from_i64(&mut vm.rt, number)?;
        crate::module::add(vm, module, name, value)?;
    }
    for method in METHODS {
        crate::module::native(&mut vm.rt, module, method)?;
    }
    Ok(module)
}

/// `PyErr_NewException("termios.error", NULL, NULL)`: a heap subclass of `Exception`.
fn new_error(vm: &mut VmThread) -> PyResult<Gc<Type>> {
    let base = vm.rt.ty(BuiltinType::Exception).value(&vm.rt);
    let mut roots = [base, Value::NONE, Value::NONE];
    let mut range = RootRange::new(roots.as_ptr(), roots.len());
    // SAFETY: `roots` stays in place until the range is unlinked below.
    unsafe { vm.rt.th.link_roots(&raw mut range) };
    let result = (|| {
        roots[1] = tuple::from_slice(&mut vm.rt, &[roots[0]])?;
        roots[2] = dict::new(&mut vm.rt)?;
        let namespace =
            Gc::<dict::Dict>::exact(roots[2]).ok_or_else(|| internal(&mut vm.rt, "namespace"))?;
        let key = intern::intern_static(&mut vm.rt, "__module__")?;
        let module = intern::intern_static(&mut vm.rt, "termios")?;
        dict::setitem(&mut vm.rt, namespace, key, module)?;
        let name = intern::intern_static(&mut vm.rt, "error")?;
        let metaclass = vm.rt.ty(BuiltinType::Type).value(&vm.rt);
        call::call(
            &mut vm.rt,
            metaclass,
            &[name, roots[1], roots[2]],
            Value::NONE,
        )
    })();
    // SAFETY: linked above.
    unsafe { vm.rt.th.unlink_roots(&raw mut range) };
    let class = result?;
    Gc::<Type>::downcast(class).ok_or_else(|| internal(&mut vm.rt, "termios.error"))
}

/// `PyErr_SetFromErrno(termios.error)`: `termios.error(errno, strerror(errno))`.
fn error(rt: &mut Rt) -> Raised {
    let errno = std::io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EIO);
    // SAFETY: strerror returns a NUL-terminated message.
    let message = unsafe { CStr::from_ptr(libc::strerror(errno)) }.to_string_lossy();
    let arguments = match (
        int::from_i64(rt, i64::from(errno)),
        string::from_str(rt, &message),
    ) {
        (Ok(number), Ok(text)) => [number, text],
        (Err(error), _) | (_, Err(error)) => return error,
    };
    // SAFETY: native module calls receive their VmThread's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let Some(class) = vm.registered_type(&ERROR_TYPE) else {
        return internal(&mut vm.rt, "termios.error");
    };
    let class = class.value(&vm.rt);
    match call::call(&mut vm.rt, class, &arguments, Value::NONE) {
        Ok(exception) => vm.rt.raise_value(exception),
        Err(error) => error,
    }
}

/// `-1` from a terminal call becomes `termios.error`.
fn check(rt: &mut Rt, result: c_int) -> PyResult<()> {
    if result == -1 { Err(error(rt)) } else { Ok(()) }
}

/// A C `long` argument (`PyLong_AsLong`).
fn c_long_arg(rt: &mut Rt, value: Value) -> PyResult<c_long> {
    let value = number::index(rt, value)?;
    int::to_i64(value)
        .map(|value| value as c_long)
        .ok_or_else(|| {
            rt.raise(
                Exc::OverflowError,
                "Python int too large to convert to C long",
            )
        })
}

/// The current attributes of `fd`.
fn attributes(rt: &mut Rt, fd: c_int) -> PyResult<libc::termios> {
    // SAFETY: an all-zero termios is valid output storage.
    let mut mode: libc::termios = unsafe { core::mem::zeroed() };
    // SAFETY: `mode` is writable.
    check(rt, unsafe { libc::tcgetattr(fd, &raw mut mode) })?;
    Ok(mode)
}

fn tcgetattr(rt: &mut Rt, _: Value, fd: Value) -> PyResult<Value> {
    let fd = file_descriptor(rt, fd)?;
    let mode = attributes(rt, fd)?;
    // SAFETY: `mode` is a valid termios.
    let (ispeed, ospeed) = unsafe {
        (
            libc::cfgetispeed(&raw const mode),
            libc::cfgetospeed(&raw const mode),
        )
    };
    let characters = list::from_slice(rt, &[])?;
    let mut values = [Value::NONE; 7];
    values[6] = characters;
    let mut range = RootRange::new(values.as_ptr(), values.len());
    // SAFETY: `values` stays in place until the range is unlinked below.
    unsafe { rt.th.link_roots(&raw mut range) };
    let result = (|| {
        let items = Gc::<list::List>::exact(values[6]).ok_or_else(|| internal(rt, "cc list"))?;
        let canonical = mode.c_lflag & libc::ICANON != 0;
        for (index, &character) in mode.c_cc.iter().enumerate() {
            let item = if !canonical && (index == libc::VMIN || index == libc::VTIME) {
                int::from_i64(rt, i64::from(character))?
            } else {
                bytes::from_bytes(rt, &[character])?
            };
            list::append(rt, items, item)?;
        }
        for (slot, field) in values.iter_mut().zip([
            mode.c_iflag as i64,
            mode.c_oflag as i64,
            mode.c_cflag as i64,
            mode.c_lflag as i64,
            ispeed as i64,
            ospeed as i64,
        ]) {
            *slot = int::from_i64(rt, field)?;
        }
        list::from_slice(rt, &values)
    })();
    // SAFETY: linked above.
    unsafe { rt.th.unlink_roots(&raw mut range) };
    result
}

fn tcsetattr(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [fd, when, term] = clinic::bind(rt, &TCSETATTR_SIGNATURE, args, names)?;
    let fd = file_descriptor(rt, fd)?;
    let when = clinic::c_int(rt, when, 0)?;
    let Some(items) = Gc::<list::List>::downcast(term).filter(|items| list::len(*items) == 7)
    else {
        return Err(rt.raise(Exc::TypeError, "tcsetattr, arg 3: must be 7 element list"));
    };
    let mut mode = attributes(rt, fd)?;
    let mut fields = [0 as c_long; 6];
    for (index, field) in fields.iter_mut().enumerate() {
        let item = list::item_at(items, index).unwrap_or(Value::NONE);
        *field = c_long_arg(rt, item)?;
    }
    mode.c_iflag = fields[0] as libc::tcflag_t;
    mode.c_oflag = fields[1] as libc::tcflag_t;
    mode.c_cflag = fields[2] as libc::tcflag_t;
    mode.c_lflag = fields[3] as libc::tcflag_t;
    let characters = list::item_at(items, 6).unwrap_or(Value::NONE);
    let Some(characters) =
        Gc::<list::List>::downcast(characters).filter(|cc| list::len(*cc) == libc::NCCS)
    else {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "tcsetattr: attributes[6] must be {} element list",
                libc::NCCS
            ),
        ));
    };
    for index in 0..libc::NCCS {
        let item = list::item_at(characters, index).unwrap_or(Value::NONE);
        let single = if rt.has_type_flags(item, TypeFlags::BYTES_SUBCLASS) {
            bytes::as_vec(item).and_then(|data| match data[..] {
                [byte] => Some(byte),
                _ => None,
            })
        } else {
            None
        };
        let character = if let Some(byte) = single {
            byte
        } else if item.is_int_or_bool() || rt.has_type_flags(item, TypeFlags::INT_SUBCLASS) {
            c_long_arg(rt, item)? as libc::cc_t
        } else {
            return Err(rt.raise(
                Exc::TypeError,
                "tcsetattr: elements of attributes must be bytes objects of length 1 or integers",
            ));
        };
        if let Some(slot) = mode.c_cc.get_mut(index) {
            *slot = character;
        }
    }
    // SAFETY: `mode` is a valid termios.
    check(rt, unsafe {
        libc::cfsetispeed(&raw mut mode, fields[4] as libc::speed_t)
    })?;
    // SAFETY: as above.
    check(rt, unsafe {
        libc::cfsetospeed(&raw mut mode, fields[5] as libc::speed_t)
    })?;
    // SAFETY: as above.
    check(rt, unsafe { libc::tcsetattr(fd, when, &raw const mode) })?;
    Ok(Value::NONE)
}

/// A positional-only `name(fd, parameter)` signature of this module.
const fn two(
    name: &'static str,
    qualified: &'static str,
    params: &'static [&'static str; 2],
) -> Signature {
    Signature {
        name,
        qualified,
        params,
        positional_only: 2,
        positional: 2,
        required: 2,
    }
}

static TCSETATTR_SIGNATURE: Signature = Signature {
    name: "tcsetattr",
    qualified: "termios.tcsetattr",
    params: &["fd", "when", "attributes"],
    positional_only: 3,
    positional: 3,
    required: 3,
};
static TCSENDBREAK_SIGNATURE: Signature =
    two("tcsendbreak", "termios.tcsendbreak", &["fd", "duration"]);
static TCFLUSH_SIGNATURE: Signature = two("tcflush", "termios.tcflush", &["fd", "queue"]);
static TCFLOW_SIGNATURE: Signature = two("tcflow", "termios.tcflow", &["fd", "action"]);
static TCSETWINSIZE_SIGNATURE: Signature =
    two("tcsetwinsize", "termios.tcsetwinsize", &["fd", "winsize"]);

/// `(fd, number)` for the `tc*` calls taking one int.
fn fd_and_int(
    rt: &mut Rt,
    signature: &Signature,
    args: &[Value],
    names: Value,
) -> PyResult<(c_int, c_int)> {
    let [fd, number] = clinic::bind(rt, signature, args, names)?;
    let fd = file_descriptor(rt, fd)?;
    let number = clinic::c_int(rt, number, 0)?;
    Ok((fd, number))
}

fn tcsendbreak(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let (fd, duration) = fd_and_int(rt, &TCSENDBREAK_SIGNATURE, args, names)?;
    // SAFETY: scalar arguments.
    check(rt, unsafe { libc::tcsendbreak(fd, duration) })?;
    Ok(Value::NONE)
}

fn tcdrain(rt: &mut Rt, _: Value, fd: Value) -> PyResult<Value> {
    let fd = file_descriptor(rt, fd)?;
    // SAFETY: scalar argument.
    check(rt, unsafe { libc::tcdrain(fd) })?;
    Ok(Value::NONE)
}

fn tcflush(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let (fd, queue) = fd_and_int(rt, &TCFLUSH_SIGNATURE, args, names)?;
    // SAFETY: scalar arguments.
    check(rt, unsafe { libc::tcflush(fd, queue) })?;
    Ok(Value::NONE)
}

fn tcflow(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let (fd, action) = fd_and_int(rt, &TCFLOW_SIGNATURE, args, names)?;
    // SAFETY: scalar arguments.
    check(rt, unsafe { libc::tcflow(fd, action) })?;
    Ok(Value::NONE)
}

/// The current window size of `fd`.
fn window(rt: &mut Rt, fd: c_int) -> PyResult<libc::winsize> {
    // SAFETY: an all-zero winsize is valid output storage.
    let mut size: libc::winsize = unsafe { core::mem::zeroed() };
    // SAFETY: TIOCGWINSZ writes one winsize.
    check(rt, unsafe {
        libc::ioctl(fd, libc::TIOCGWINSZ, &raw mut size)
    })?;
    Ok(size)
}

fn tcgetwinsize(rt: &mut Rt, _: Value, fd: Value) -> PyResult<Value> {
    let fd = file_descriptor(rt, fd)?;
    let size = window(rt, fd)?;
    let rows = int::from_i64(rt, i64::from(size.ws_row))?;
    let columns = int::from_i64(rt, i64::from(size.ws_col))?;
    tuple::from_slice(rt, &[rows, columns])
}

fn tcsetwinsize(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [fd, winsize] = clinic::bind(rt, &TCSETWINSIZE_SIGNATURE, args, names)?;
    let fd = file_descriptor(rt, fd)?;
    let ty = rt.type_of(winsize);
    let sequence =
        ty.slot(Slot::GetItem).is_some() && !rt.has_type_flags(winsize, TypeFlags::DICT_SUBCLASS);
    let length = if sequence {
        if let Ok(length) = container::len(rt, winsize) {
            Some(length)
        } else {
            let _ = rt.take_exception();
            None
        }
    } else {
        None
    };
    if length != Some(2) {
        return Err(rt.raise(
            Exc::TypeError,
            "tcsetwinsize, arg 2: must be a two-item sequence",
        ));
    }
    let mut dimensions = [0 as c_long; 2];
    for (index, dimension) in dimensions.iter_mut().enumerate() {
        let key = int::from_i64(rt, index as i64)?;
        let item = container::getitem(rt, winsize, key)?;
        *dimension = c_long_arg(rt, item)?;
    }
    let mut size = window(rt, fd)?;
    let (Ok(rows), Ok(columns)) = (u16::try_from(dimensions[0]), u16::try_from(dimensions[1]))
    else {
        return Err(rt.raise(Exc::OverflowError, "winsize value(s) out of range."));
    };
    size.ws_row = rows;
    size.ws_col = columns;
    // SAFETY: TIOCSWINSZ reads one winsize.
    check(rt, unsafe {
        libc::ioctl(fd, libc::TIOCSWINSZ, &raw const size)
    })?;
    Ok(Value::NONE)
}

/// Module constants on macOS (values from `libc`; the ones it lacks are CPython 3.14.6's on
/// macOS arm64).
#[cfg(target_os = "macos")]
static CONSTANTS: &[(&str, i64)] = &[
    ("ALTWERASE", libc::ALTWERASE as i64),
    ("B0", libc::B0 as i64),
    ("B110", libc::B110 as i64),
    ("B115200", libc::B115200 as i64),
    ("B1200", libc::B1200 as i64),
    ("B134", libc::B134 as i64),
    ("B14400", libc::B14400 as i64),
    ("B150", libc::B150 as i64),
    ("B1800", libc::B1800 as i64),
    ("B19200", libc::B19200 as i64),
    ("B200", libc::B200 as i64),
    ("B230400", libc::B230400 as i64),
    ("B2400", libc::B2400 as i64),
    ("B28800", libc::B28800 as i64),
    ("B300", libc::B300 as i64),
    ("B38400", libc::B38400 as i64),
    ("B4800", libc::B4800 as i64),
    ("B50", libc::B50 as i64),
    ("B57600", libc::B57600 as i64),
    ("B600", libc::B600 as i64),
    ("B7200", libc::B7200 as i64),
    ("B75", libc::B75 as i64),
    ("B76800", libc::B76800 as i64),
    ("B9600", libc::B9600 as i64),
    ("BRKINT", libc::BRKINT as i64),
    ("BS0", libc::BS0 as i64),
    ("BS1", libc::BS1 as i64),
    ("BSDLY", libc::BSDLY as i64),
    ("CCAR_OFLOW", 1048576), // not in `libc`
    ("CCTS_OFLOW", 65536),   // not in `libc`
    ("CDSR_OFLOW", 524288),  // not in `libc`
    ("CDSUSP", 25),          // not in `libc`
    ("CDTR_IFLOW", 262144),  // not in `libc`
    ("CEOF", 4),             // not in `libc`
    ("CEOL", 255),           // not in `libc`
    ("CEOT", 4),             // not in `libc`
    ("CERASE", 127),         // not in `libc`
    ("CFLUSH", 15),          // not in `libc`
    ("CIGNORE", libc::CIGNORE as i64),
    ("CINTR", 3),   // not in `libc`
    ("CKILL", 21),  // not in `libc`
    ("CLNEXT", 22), // not in `libc`
    ("CLOCAL", libc::CLOCAL as i64),
    ("CQUIT", 28), // not in `libc`
    ("CR0", libc::CR0 as i64),
    ("CR1", libc::CR1 as i64),
    ("CR2", libc::CR2 as i64),
    ("CR3", libc::CR3 as i64),
    ("CRDLY", libc::CRDLY as i64),
    ("CREAD", libc::CREAD as i64),
    ("CRPRNT", 18), // not in `libc`
    ("CRTSCTS", libc::CRTSCTS as i64),
    ("CRTS_IFLOW", 131072), // not in `libc`
    ("CS5", libc::CS5 as i64),
    ("CS6", libc::CS6 as i64),
    ("CS7", libc::CS7 as i64),
    ("CS8", libc::CS8 as i64),
    ("CSIZE", libc::CSIZE as i64),
    ("CSTART", 17), // not in `libc`
    ("CSTOP", 19),  // not in `libc`
    ("CSTOPB", libc::CSTOPB as i64),
    ("CSUSP", 26),   // not in `libc`
    ("CWERASE", 23), // not in `libc`
    ("ECHO", libc::ECHO as i64),
    ("ECHOCTL", libc::ECHOCTL as i64),
    ("ECHOE", libc::ECHOE as i64),
    ("ECHOK", libc::ECHOK as i64),
    ("ECHOKE", libc::ECHOKE as i64),
    ("ECHONL", libc::ECHONL as i64),
    ("ECHOPRT", libc::ECHOPRT as i64),
    ("EXTA", libc::EXTA as i64),
    ("EXTB", libc::EXTB as i64),
    ("EXTPROC", libc::EXTPROC as i64),
    ("FF0", libc::FF0 as i64),
    ("FF1", libc::FF1 as i64),
    ("FFDLY", libc::FFDLY as i64),
    ("FIOASYNC", libc::FIOASYNC as i64),
    ("FIOCLEX", libc::FIOCLEX as i64),
    ("FIONBIO", libc::FIONBIO as i64),
    ("FIONCLEX", libc::FIONCLEX as i64),
    ("FIONREAD", libc::FIONREAD as i64),
    ("FLUSHO", libc::FLUSHO as i64),
    ("HUPCL", libc::HUPCL as i64),
    ("ICANON", libc::ICANON as i64),
    ("ICRNL", libc::ICRNL as i64),
    ("IEXTEN", libc::IEXTEN as i64),
    ("IGNBRK", libc::IGNBRK as i64),
    ("IGNCR", libc::IGNCR as i64),
    ("IGNPAR", libc::IGNPAR as i64),
    ("IMAXBEL", libc::IMAXBEL as i64),
    ("INLCR", libc::INLCR as i64),
    ("INPCK", libc::INPCK as i64),
    ("ISIG", libc::ISIG as i64),
    ("ISTRIP", libc::ISTRIP as i64),
    ("IUTF8", libc::IUTF8 as i64),
    ("IXANY", libc::IXANY as i64),
    ("IXOFF", libc::IXOFF as i64),
    ("IXON", libc::IXON as i64),
    ("MDMBUF", libc::MDMBUF as i64),
    ("NCCS", libc::NCCS as i64),
    ("NL0", libc::NL0 as i64),
    ("NL1", libc::NL1 as i64),
    ("NL2", 512), // not in `libc`
    ("NL3", 768), // not in `libc`
    ("NLDLY", libc::NLDLY as i64),
    ("NOFLSH", libc::NOFLSH as i64),
    ("NOKERNINFO", libc::NOKERNINFO as i64),
    ("OCRNL", libc::OCRNL as i64),
    ("OFDEL", libc::OFDEL as i64),
    ("OFILL", libc::OFILL as i64),
    ("ONLCR", libc::ONLCR as i64),
    ("ONLRET", libc::ONLRET as i64),
    ("ONOCR", libc::ONOCR as i64),
    ("ONOEOT", libc::ONOEOT as i64),
    ("OPOST", libc::OPOST as i64),
    ("OXTABS", libc::OXTABS as i64),
    ("PARENB", libc::PARENB as i64),
    ("PARMRK", libc::PARMRK as i64),
    ("PARODD", libc::PARODD as i64),
    ("PENDIN", libc::PENDIN as i64),
    ("TAB0", libc::TAB0 as i64),
    ("TAB1", libc::TAB1 as i64),
    ("TAB2", libc::TAB2 as i64),
    ("TAB3", libc::TAB3 as i64),
    ("TABDLY", libc::TABDLY as i64),
    ("TCIFLUSH", libc::TCIFLUSH as i64),
    ("TCIOFF", libc::TCIOFF as i64),
    ("TCIOFLUSH", libc::TCIOFLUSH as i64),
    ("TCION", libc::TCION as i64),
    ("TCOFLUSH", libc::TCOFLUSH as i64),
    ("TCOOFF", libc::TCOOFF as i64),
    ("TCOON", libc::TCOON as i64),
    ("TCSADRAIN", libc::TCSADRAIN as i64),
    ("TCSAFLUSH", libc::TCSAFLUSH as i64),
    ("TCSANOW", libc::TCSANOW as i64),
    ("TCSASOFT", 16), // not in `libc`
    ("TIOCCONS", libc::TIOCCONS as i64),
    ("TIOCEXCL", libc::TIOCEXCL as i64),
    ("TIOCGETD", libc::TIOCGETD as i64),
    ("TIOCGPGRP", libc::TIOCGPGRP as i64),
    ("TIOCGSIZE", 1074295912), // not in `libc`
    ("TIOCGWINSZ", libc::TIOCGWINSZ as i64),
    ("TIOCMBIC", libc::TIOCMBIC as i64),
    ("TIOCMBIS", libc::TIOCMBIS as i64),
    ("TIOCMGET", libc::TIOCMGET as i64),
    ("TIOCMSET", libc::TIOCMSET as i64),
    ("TIOCM_CAR", libc::TIOCM_CAR as i64),
    ("TIOCM_CD", libc::TIOCM_CD as i64),
    ("TIOCM_CTS", libc::TIOCM_CTS as i64),
    ("TIOCM_DSR", libc::TIOCM_DSR as i64),
    ("TIOCM_DTR", libc::TIOCM_DTR as i64),
    ("TIOCM_LE", libc::TIOCM_LE as i64),
    ("TIOCM_RI", libc::TIOCM_RI as i64),
    ("TIOCM_RNG", libc::TIOCM_RNG as i64),
    ("TIOCM_RTS", libc::TIOCM_RTS as i64),
    ("TIOCM_SR", libc::TIOCM_SR as i64),
    ("TIOCM_ST", libc::TIOCM_ST as i64),
    ("TIOCNOTTY", libc::TIOCNOTTY as i64),
    ("TIOCNXCL", libc::TIOCNXCL as i64),
    ("TIOCOUTQ", libc::TIOCOUTQ as i64),
    ("TIOCPKT", libc::TIOCPKT as i64),
    ("TIOCPKT_DATA", libc::TIOCPKT_DATA as i64),
    ("TIOCPKT_DOSTOP", libc::TIOCPKT_DOSTOP as i64),
    ("TIOCPKT_FLUSHREAD", libc::TIOCPKT_FLUSHREAD as i64),
    ("TIOCPKT_FLUSHWRITE", libc::TIOCPKT_FLUSHWRITE as i64),
    ("TIOCPKT_NOSTOP", libc::TIOCPKT_NOSTOP as i64),
    ("TIOCPKT_START", libc::TIOCPKT_START as i64),
    ("TIOCPKT_STOP", libc::TIOCPKT_STOP as i64),
    ("TIOCSCTTY", libc::TIOCSCTTY as i64),
    ("TIOCSETD", libc::TIOCSETD as i64),
    ("TIOCSPGRP", libc::TIOCSPGRP as i64),
    ("TIOCSSIZE", 2148037735), // not in `libc`
    ("TIOCSTI", libc::TIOCSTI as i64),
    ("TIOCSWINSZ", libc::TIOCSWINSZ as i64),
    ("TOSTOP", libc::TOSTOP as i64),
    ("VDISCARD", libc::VDISCARD as i64),
    ("VDSUSP", libc::VDSUSP as i64),
    ("VEOF", libc::VEOF as i64),
    ("VEOL", libc::VEOL as i64),
    ("VEOL2", libc::VEOL2 as i64),
    ("VERASE", libc::VERASE as i64),
    ("VINTR", libc::VINTR as i64),
    ("VKILL", libc::VKILL as i64),
    ("VLNEXT", libc::VLNEXT as i64),
    ("VMIN", libc::VMIN as i64),
    ("VQUIT", libc::VQUIT as i64),
    ("VREPRINT", libc::VREPRINT as i64),
    ("VSTART", libc::VSTART as i64),
    ("VSTATUS", libc::VSTATUS as i64),
    ("VSTOP", libc::VSTOP as i64),
    ("VSUSP", libc::VSUSP as i64),
    ("VT0", libc::VT0 as i64),
    ("VT1", libc::VT1 as i64),
    ("VTDLY", libc::VTDLY as i64),
    ("VTIME", libc::VTIME as i64),
    ("VWERASE", libc::VWERASE as i64),
    ("_POSIX_VDISABLE", libc::_POSIX_VDISABLE as i64),
];

/// Module constants with glibc (values from `libc`; the ones it lacks carry their
/// `<sys/ttydefaults.h>`, `<asm-generic/ioctls.h>` and `<linux/tty.h>` values).
#[cfg(target_os = "linux")]
static CONSTANTS: &[(&str, i64)] = &[
    ("B0", libc::B0 as i64),
    ("B1000000", libc::B1000000 as i64),
    ("B110", libc::B110 as i64),
    ("B115200", libc::B115200 as i64),
    ("B1152000", libc::B1152000 as i64),
    ("B1200", libc::B1200 as i64),
    ("B134", libc::B134 as i64),
    ("B150", libc::B150 as i64),
    ("B1500000", libc::B1500000 as i64),
    ("B1800", libc::B1800 as i64),
    ("B19200", libc::B19200 as i64),
    ("B200", libc::B200 as i64),
    ("B2000000", libc::B2000000 as i64),
    ("B230400", libc::B230400 as i64),
    ("B2400", libc::B2400 as i64),
    ("B2500000", libc::B2500000 as i64),
    ("B300", libc::B300 as i64),
    ("B3000000", libc::B3000000 as i64),
    ("B3500000", libc::B3500000 as i64),
    ("B38400", libc::B38400 as i64),
    ("B4000000", libc::B4000000 as i64),
    ("B460800", libc::B460800 as i64),
    ("B4800", libc::B4800 as i64),
    ("B50", libc::B50 as i64),
    ("B500000", libc::B500000 as i64),
    ("B57600", libc::B57600 as i64),
    ("B576000", libc::B576000 as i64),
    ("B600", libc::B600 as i64),
    ("B75", libc::B75 as i64),
    ("B921600", libc::B921600 as i64),
    ("B9600", libc::B9600 as i64),
    ("BRKINT", libc::BRKINT as i64),
    ("BS0", libc::BS0 as i64),
    ("BS1", libc::BS1 as i64),
    ("BSDLY", libc::BSDLY as i64),
    ("CBAUD", libc::CBAUD as i64),
    ("CBAUDEX", libc::CBAUDEX as i64),
    ("CDSUSP", 25),  // not in `libc`
    ("CEOF", 4),     // not in `libc`
    ("CEOL", 0),     // not in `libc`
    ("CEOT", 4),     // not in `libc`
    ("CERASE", 127), // not in `libc`
    ("CFLUSH", 15),  // not in `libc`
    ("CIBAUD", libc::CIBAUD as i64),
    ("CINTR", 3),   // not in `libc`
    ("CKILL", 21),  // not in `libc`
    ("CLNEXT", 22), // not in `libc`
    ("CLOCAL", libc::CLOCAL as i64),
    ("CMSPAR", libc::CMSPAR as i64),
    ("CQUIT", 28), // not in `libc`
    ("CR0", libc::CR0 as i64),
    ("CR1", libc::CR1 as i64),
    ("CR2", libc::CR2 as i64),
    ("CR3", libc::CR3 as i64),
    ("CRDLY", libc::CRDLY as i64),
    ("CREAD", libc::CREAD as i64),
    ("CRPRNT", 18), // not in `libc`
    ("CRTSCTS", libc::CRTSCTS as i64),
    ("CS5", libc::CS5 as i64),
    ("CS6", libc::CS6 as i64),
    ("CS7", libc::CS7 as i64),
    ("CS8", libc::CS8 as i64),
    ("CSIZE", libc::CSIZE as i64),
    ("CSTART", 17), // not in `libc`
    ("CSTOP", 19),  // not in `libc`
    ("CSTOPB", libc::CSTOPB as i64),
    ("CSUSP", 26),   // not in `libc`
    ("CWERASE", 23), // not in `libc`
    ("ECHO", libc::ECHO as i64),
    ("ECHOCTL", libc::ECHOCTL as i64),
    ("ECHOE", libc::ECHOE as i64),
    ("ECHOK", libc::ECHOK as i64),
    ("ECHOKE", libc::ECHOKE as i64),
    ("ECHONL", libc::ECHONL as i64),
    ("ECHOPRT", libc::ECHOPRT as i64),
    ("EXTA", libc::EXTA as i64),
    ("EXTB", libc::EXTB as i64),
    ("EXTPROC", libc::EXTPROC as i64),
    ("FF0", libc::FF0 as i64),
    ("FF1", libc::FF1 as i64),
    ("FFDLY", libc::FFDLY as i64),
    ("FIOASYNC", libc::FIOASYNC as i64),
    ("FIOCLEX", libc::FIOCLEX as i64),
    ("FIONBIO", libc::FIONBIO as i64),
    ("FIONCLEX", libc::FIONCLEX as i64),
    ("FIONREAD", libc::FIONREAD as i64),
    ("FLUSHO", libc::FLUSHO as i64),
    ("HUPCL", libc::HUPCL as i64),
    ("ICANON", libc::ICANON as i64),
    ("ICRNL", libc::ICRNL as i64),
    ("IEXTEN", libc::IEXTEN as i64),
    ("IGNBRK", libc::IGNBRK as i64),
    ("IGNCR", libc::IGNCR as i64),
    ("IGNPAR", libc::IGNPAR as i64),
    ("IMAXBEL", libc::IMAXBEL as i64),
    ("INLCR", libc::INLCR as i64),
    ("INPCK", libc::INPCK as i64),
    ("IOCSIZE_MASK", 1073676288), // not in `libc`
    ("IOCSIZE_SHIFT", 16),        // not in `libc`
    ("ISIG", libc::ISIG as i64),
    ("ISTRIP", libc::ISTRIP as i64),
    ("IUCLC", libc::IUCLC as i64),
    ("IUTF8", libc::IUTF8 as i64),
    ("IXANY", libc::IXANY as i64),
    ("IXOFF", libc::IXOFF as i64),
    ("IXON", libc::IXON as i64),
    ("NCC", 8), // not in `libc`
    ("NCCS", libc::NCCS as i64),
    ("NL0", libc::NL0 as i64),
    ("NL1", libc::NL1 as i64),
    ("NLDLY", libc::NLDLY as i64),
    ("NOFLSH", libc::NOFLSH as i64),
    ("N_6PACK", 7),         // not in `libc`
    ("N_AX25", 5),          // not in `libc`
    ("N_HCI", 15),          // not in `libc`
    ("N_HDLC", 13),         // not in `libc`
    ("N_IRDA", 11),         // not in `libc`
    ("N_MASC", 8),          // not in `libc`
    ("N_MOUSE", 2),         // not in `libc`
    ("N_PPP", 3),           // not in `libc`
    ("N_PROFIBUS_FDL", 10), // not in `libc`
    ("N_R3964", 9),         // not in `libc`
    ("N_SLIP", 1),          // not in `libc`
    ("N_SMSBLOCK", 12),     // not in `libc`
    ("N_STRIP", 4),         // not in `libc`
    ("N_SYNC_PPP", 14),     // not in `libc`
    ("N_TTY", 0),           // not in `libc`
    ("N_X25", 6),           // not in `libc`
    ("OCRNL", libc::OCRNL as i64),
    ("OFDEL", libc::OFDEL as i64),
    ("OFILL", libc::OFILL as i64),
    ("OLCUC", libc::OLCUC as i64),
    ("ONLCR", libc::ONLCR as i64),
    ("ONLRET", libc::ONLRET as i64),
    ("ONOCR", libc::ONOCR as i64),
    ("OPOST", libc::OPOST as i64),
    ("PARENB", libc::PARENB as i64),
    ("PARMRK", libc::PARMRK as i64),
    ("PARODD", libc::PARODD as i64),
    ("PENDIN", libc::PENDIN as i64),
    ("TAB0", libc::TAB0 as i64),
    ("TAB1", libc::TAB1 as i64),
    ("TAB2", libc::TAB2 as i64),
    ("TAB3", libc::TAB3 as i64),
    ("TABDLY", libc::TABDLY as i64),
    ("TCFLSH", libc::TCFLSH as i64),
    ("TCGETA", libc::TCGETA as i64),
    ("TCGETS", libc::TCGETS as i64),
    ("TCIFLUSH", libc::TCIFLUSH as i64),
    ("TCIOFF", libc::TCIOFF as i64),
    ("TCIOFLUSH", libc::TCIOFLUSH as i64),
    ("TCION", libc::TCION as i64),
    ("TCOFLUSH", libc::TCOFLUSH as i64),
    ("TCOOFF", libc::TCOOFF as i64),
    ("TCOON", libc::TCOON as i64),
    ("TCSADRAIN", libc::TCSADRAIN as i64),
    ("TCSAFLUSH", libc::TCSAFLUSH as i64),
    ("TCSANOW", libc::TCSANOW as i64),
    ("TCSBRK", libc::TCSBRK as i64),
    ("TCSBRKP", libc::TCSBRKP as i64),
    ("TCSETA", libc::TCSETA as i64),
    ("TCSETAF", libc::TCSETAF as i64),
    ("TCSETAW", libc::TCSETAW as i64),
    ("TCSETS", libc::TCSETS as i64),
    ("TCSETSF", libc::TCSETSF as i64),
    ("TCSETSW", libc::TCSETSW as i64),
    ("TCXONC", libc::TCXONC as i64),
    ("TIOCCONS", libc::TIOCCONS as i64),
    ("TIOCEXCL", libc::TIOCEXCL as i64),
    ("TIOCGETD", libc::TIOCGETD as i64),
    ("TIOCGEXCL", libc::TIOCGEXCL as i64),
    ("TIOCGICOUNT", libc::TIOCGICOUNT as i64),
    ("TIOCGLCKTRMIOS", libc::TIOCGLCKTRMIOS as i64),
    ("TIOCGPGRP", libc::TIOCGPGRP as i64),
    ("TIOCGPKT", libc::TIOCGPKT as i64),
    ("TIOCGPTLCK", libc::TIOCGPTLCK as i64),
    ("TIOCGPTN", libc::TIOCGPTN as i64),
    ("TIOCGPTPEER", libc::TIOCGPTPEER as i64),
    ("TIOCGSERIAL", libc::TIOCGSERIAL as i64),
    ("TIOCGSOFTCAR", libc::TIOCGSOFTCAR as i64),
    ("TIOCGWINSZ", libc::TIOCGWINSZ as i64),
    ("TIOCINQ", libc::TIOCINQ as i64),
    ("TIOCLINUX", libc::TIOCLINUX as i64),
    ("TIOCMBIC", libc::TIOCMBIC as i64),
    ("TIOCMBIS", libc::TIOCMBIS as i64),
    ("TIOCMGET", libc::TIOCMGET as i64),
    ("TIOCMIWAIT", libc::TIOCMIWAIT as i64),
    ("TIOCMSET", libc::TIOCMSET as i64),
    ("TIOCM_CAR", libc::TIOCM_CAR as i64),
    ("TIOCM_CD", libc::TIOCM_CD as i64),
    ("TIOCM_CTS", libc::TIOCM_CTS as i64),
    ("TIOCM_DSR", libc::TIOCM_DSR as i64),
    ("TIOCM_DTR", libc::TIOCM_DTR as i64),
    ("TIOCM_LE", libc::TIOCM_LE as i64),
    ("TIOCM_RI", libc::TIOCM_RI as i64),
    ("TIOCM_RNG", libc::TIOCM_RNG as i64),
    ("TIOCM_RTS", libc::TIOCM_RTS as i64),
    ("TIOCM_SR", libc::TIOCM_SR as i64),
    ("TIOCM_ST", libc::TIOCM_ST as i64),
    ("TIOCNOTTY", libc::TIOCNOTTY as i64),
    ("TIOCNXCL", libc::TIOCNXCL as i64),
    ("TIOCOUTQ", libc::TIOCOUTQ as i64),
    ("TIOCPKT", libc::TIOCPKT as i64),
    ("TIOCPKT_DATA", 0),       // not in `libc`
    ("TIOCPKT_DOSTOP", 32),    // not in `libc`
    ("TIOCPKT_FLUSHREAD", 1),  // not in `libc`
    ("TIOCPKT_FLUSHWRITE", 2), // not in `libc`
    ("TIOCPKT_NOSTOP", 16),    // not in `libc`
    ("TIOCPKT_START", 8),      // not in `libc`
    ("TIOCPKT_STOP", 4),       // not in `libc`
    ("TIOCSCTTY", libc::TIOCSCTTY as i64),
    ("TIOCSERCONFIG", libc::TIOCSERCONFIG as i64),
    ("TIOCSERGETLSR", libc::TIOCSERGETLSR as i64),
    ("TIOCSERGETMULTI", libc::TIOCSERGETMULTI as i64),
    ("TIOCSERGSTRUCT", libc::TIOCSERGSTRUCT as i64),
    ("TIOCSERGWILD", libc::TIOCSERGWILD as i64),
    ("TIOCSERSETMULTI", libc::TIOCSERSETMULTI as i64),
    ("TIOCSERSWILD", libc::TIOCSERSWILD as i64),
    ("TIOCSER_TEMT", 1), // not in `libc`
    ("TIOCSETD", libc::TIOCSETD as i64),
    ("TIOCSLCKTRMIOS", libc::TIOCSLCKTRMIOS as i64),
    ("TIOCSPGRP", libc::TIOCSPGRP as i64),
    ("TIOCSPTLCK", libc::TIOCSPTLCK as i64),
    ("TIOCSSERIAL", libc::TIOCSSERIAL as i64),
    ("TIOCSSOFTCAR", libc::TIOCSSOFTCAR as i64),
    ("TIOCSTI", libc::TIOCSTI as i64),
    ("TIOCSWINSZ", libc::TIOCSWINSZ as i64),
    ("TIOCVHANGUP", libc::TIOCVHANGUP as i64),
    ("TOSTOP", libc::TOSTOP as i64),
    ("VDISCARD", libc::VDISCARD as i64),
    ("VEOF", libc::VEOF as i64),
    ("VEOL", libc::VEOL as i64),
    ("VEOL2", libc::VEOL2 as i64),
    ("VERASE", libc::VERASE as i64),
    ("VINTR", libc::VINTR as i64),
    ("VKILL", libc::VKILL as i64),
    ("VLNEXT", libc::VLNEXT as i64),
    ("VMIN", libc::VMIN as i64),
    ("VQUIT", libc::VQUIT as i64),
    ("VREPRINT", libc::VREPRINT as i64),
    ("VSTART", libc::VSTART as i64),
    ("VSTOP", libc::VSTOP as i64),
    ("VSUSP", libc::VSUSP as i64),
    ("VSWTC", libc::VSWTC as i64),
    ("VT0", libc::VT0 as i64),
    ("VT1", libc::VT1 as i64),
    ("VTDLY", libc::VTDLY as i64),
    ("VTIME", libc::VTIME as i64),
    ("VWERASE", libc::VWERASE as i64),
    ("XCASE", libc::XCASE as i64),
    ("XTABS", libc::XTABS as i64),
    ("_POSIX_VDISABLE", libc::_POSIX_VDISABLE as i64),
];

const TERMIOS_TCDRAIN_DOC: &str = "tcdrain($module, fd, /)\n--\n\nWait until all output written to file descriptor fd has been transmitted.";
const TERMIOS_TCFLOW_DOC: &str = "tcflow($module, fd, action, /)\n--\n\nSuspend or resume input or output on file descriptor fd.\n\nThe action argument can be termios.TCOOFF to suspend output,\ntermios.TCOON to restart output, termios.TCIOFF to suspend input,\nor termios.TCION to restart input.";
const TERMIOS_TCFLUSH_DOC: &str = "tcflush($module, fd, queue, /)\n--\n\nDiscard queued data on file descriptor fd.\n\nThe queue selector specifies which queue: termios.TCIFLUSH for the input\nqueue, termios.TCOFLUSH for the output queue, or termios.TCIOFLUSH for\nboth queues.";
const TERMIOS_TCGETATTR_DOC: &str = "tcgetattr($module, fd, /)\n--\n\nGet the tty attributes for file descriptor fd.\n\nReturns a list [iflag, oflag, cflag, lflag, ispeed, ospeed, cc]\nwhere cc is a list of the tty special characters (each a string of\nlength 1, except the items with indices VMIN and VTIME, which are\nintegers when these fields are defined).  The interpretation of the\nflags and the speeds as well as the indexing in the cc array must be\ndone using the symbolic constants defined in this module.";
const TERMIOS_TCGETWINSIZE_DOC: &str = "tcgetwinsize($module, fd, /)\n--\n\nGet the tty winsize for file descriptor fd.\n\nReturns a tuple (ws_row, ws_col).";
const TERMIOS_TCSENDBREAK_DOC: &str = "tcsendbreak($module, fd, duration, /)\n--\n\nSend a break on file descriptor fd.\n\nA zero duration sends a break for 0.25-0.5 seconds; a nonzero duration\nhas a system dependent meaning.";
const TERMIOS_TCSETATTR_DOC: &str = "tcsetattr($module, fd, when, attributes, /)\n--\n\nSet the tty attributes for file descriptor fd.\n\nThe attributes to be set are taken from the attributes argument, which\nis a list like the one returned by tcgetattr(). The when argument\ndetermines when the attributes are changed: termios.TCSANOW to\nchange immediately, termios.TCSADRAIN to change after transmitting all\nqueued output, or termios.TCSAFLUSH to change after transmitting all\nqueued output and discarding all queued input.";
const TERMIOS_TCSETWINSIZE_DOC: &str = "tcsetwinsize($module, fd, winsize, /)\n--\n\nSet the tty winsize for file descriptor fd.\n\nThe winsize to be set is taken from the winsize argument, which\nis a two-item tuple (ws_row, ws_col) like the one returned by\ntcgetwinsize().";
