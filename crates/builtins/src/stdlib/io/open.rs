//! Python's open factory, code-file opening and default-encoding selection.

use super::*;
use crate::stdlib::posix::fd;
use objects::{TypeFlags, repr};

/// Native definition shared by builtins.open and the lazy `_io` module.
pub(super) static OPEN: MethodDef = MethodDef::method("open", NativeFn::Keywords(open));
/// The shared `builtins.open` / `_io.open` function object.
pub static OPEN_FUNCTION: StateKey = StateKey::new("_io.open");
static OPEN_CODE: MethodDef = MethodDef::method("open_code", NativeFn::Keywords(open_code));
static TEXT_ENCODING: MethodDef = MethodDef::method(
    "text_encoding",
    NativeFn::Positional {
        min: 1,
        max: 2,
        f: text_encoding,
    },
);

/// Adds the module's three native function objects.
pub(super) fn populate(vm: &mut VmThread, module: Value) -> PyResult<()> {
    let function = vm.state(&OPEN_FUNCTION);
    if function.is_unbound() {
        let function = crate::module::native(&mut vm.rt, module, &OPEN)?;
        vm.set_state(&OPEN_FUNCTION, function);
    } else {
        crate::module::add(vm, module, "open", function)?;
    }
    for function in [&OPEN_CODE, &TEXT_ENCODING] {
        crate::module::native(&mut vm.rt, module, function)?;
    }
    Ok(())
}

/// Installs the canonical native open callable before `_io` is imported.
pub(super) fn install_builtin(vm: &mut VmThread, builtins: Value) -> PyResult<()> {
    let function = vm.state(&OPEN_FUNCTION);
    if function.is_unbound() {
        let function = crate::module::native(&mut vm.rt, builtins, &OPEN)?;
        vm.set_state(&OPEN_FUNCTION, function);
    } else {
        crate::module::add(vm, builtins, "open", function)?;
    }
    Ok(())
}

struct Mode {
    primary: Option<char>,
    updating: bool,
    binary: bool,
}

fn invalid_mode(rt: &mut Rt, value: Value) -> PyResult<Raised> {
    let text = repr::repr(rt, value)?;
    let text = Gc::<string::Str>::downcast(text).expect("repr string");
    Ok(rt.raise(Exc::ValueError, format!("invalid mode: {}", *text)))
}

fn parse_mode(rt: &mut Rt, value: Value) -> PyResult<Mode> {
    let Some(text) = Gc::<string::Str>::downcast(value) else {
        let actual = if value.is_none() {
            "None".to_owned()
        } else {
            rt.type_name(value).to_string()
        };
        return Err(rt.raise(
            Exc::TypeError,
            format!("open() argument 'mode' must be str, not {actual}"),
        ));
    };
    let mut seen = 0u8;
    let mut primary = None;
    let mut primary_count = 0;
    for cp in string::code_points(text) {
        let (bit, mode) = match cp {
            114 => (1, Some('r')),
            119 => (2, Some('w')),
            120 => (4, Some('x')),
            97 => (8, Some('a')),
            43 => (16, None),
            98 => (32, None),
            116 => (64, None),
            0 => return Err(rt.raise(Exc::ValueError, "embedded null character")),
            _ => return Err(invalid_mode(rt, value)?),
        };
        if seen & bit != 0 {
            return Err(invalid_mode(rt, value)?);
        }
        seen |= bit;
        if let Some(mode) = mode {
            primary = Some(mode);
            primary_count += 1;
        }
    }
    if seen & 32 != 0 && seen & 64 != 0 {
        return Err(rt.raise(Exc::ValueError, "can't have text and binary mode at once"));
    }
    if primary_count > 1 {
        return Err(rt.raise(
            Exc::ValueError,
            "must have exactly one of create/read/write/append mode",
        ));
    }
    Ok(Mode {
        primary,
        updating: seen & 16 != 0,
        binary: seen & 32 != 0,
    })
}

fn optional_string(rt: &mut Rt, value: Value, parameter: &str) -> PyResult<()> {
    if value.is_none() {
        return Ok(());
    }
    let Some(text) = Gc::<string::Str>::downcast(value) else {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "open() argument '{parameter}' must be str or None, not {}",
                rt.type_name(value)
            ),
        ));
    };
    if string::code_points(text).any(|cp| cp == 0) {
        return Err(rt.raise(Exc::ValueError, "embedded null character"));
    }
    Ok(())
}

/// `PyNumber_Check`: an int, float or complex, or anything with `__index__`, `__int__` or
/// `__float__`.
fn is_number(rt: &Rt, value: Value) -> bool {
    if value.is_int_or_bool() || value.is_float() {
        return true;
    }
    let ty = rt.type_of(value);
    [
        objects::Slot::Index,
        objects::Slot::Int,
        objects::Slot::Float,
    ]
    .into_iter()
    .any(|slot| ty.slot(slot).is_some())
        || objects::mro::is_subtype(ty, rt.ty(BuiltinType::Complex))
}

fn open(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [
        file,
        mode,
        buffering,
        encoding,
        errors,
        newline,
        closefd,
        opener,
    ] = bind(
        rt,
        "open",
        args,
        names,
        [
            "file",
            "mode",
            "buffering",
            "encoding",
            "errors",
            "newline",
            "closefd",
            "opener",
        ],
        1,
        8,
    )?;
    // `PyNumber_Check(file)` keeps descriptors as they are; anything else goes through
    // `os.fspath`, so `.name` of every layer is the str or bytes path, not the path object.
    let file = if is_number(rt, file) {
        file
    } else {
        fd::path_value(rt, file)?
    };
    let mode = if mode.is_missing() {
        rt.shared().consts.latin1_chars[usize::from(b'r')]
    } else {
        mode
    };
    let buffering = if buffering.is_missing() {
        -1
    } else {
        fd::descriptor(rt, buffering)?
    };
    let encoding = default(encoding, Value::NONE);
    let errors = default(errors, Value::NONE);
    let newline = default(newline, Value::NONE);
    optional_string(rt, encoding, "encoding")?;
    optional_string(rt, errors, "errors")?;
    optional_string(rt, newline, "newline")?;
    let parsed = parse_mode(rt, mode)?;
    if parsed.binary {
        for (value, message) in [
            (encoding, "binary mode doesn't take an encoding argument"),
            (errors, "binary mode doesn't take an errors argument"),
            (newline, "binary mode doesn't take a newline argument"),
        ] {
            if !value.is_none() {
                return Err(rt.raise(Exc::ValueError, message));
            }
        }
        if buffering == 1 {
            // SAFETY: this native factory receives the runtime of its VmThread.
            let vm = unsafe { VmThread::from_rt(rt) };
            let category = vm.rt.ty(BuiltinType::RuntimeWarning).value(&vm.rt);
            vm.warn(category, "line buffering (buffering=1) isn't supported in binary mode, the default buffer size will be used", 1)?;
        }
    }
    let mut raw_mode = String::with_capacity(2);
    if let Some(primary) = parsed.primary {
        raw_mode.push(primary);
    }
    if parsed.updating {
        raw_mode.push('+');
    }
    let raw_mode = string::from_str(rt, &raw_mode)?;
    let raw = construct(
        rt,
        &FILE_IO,
        &[
            file,
            raw_mode,
            default(closefd, Value::TRUE),
            default(opener, Value::NONE),
        ],
    )?;
    let mut owned = raw;
    let result = (|| {
        let mut buffering = buffering;
        let mut line_buffering = false;
        if buffering == 1 {
            buffering = -1;
            line_buffering = true;
        } else if buffering < 0 {
            let terminal = call_method(rt, raw, "_isatty_open_only", &[])?;
            line_buffering = number::truthy(rt, terminal)?;
        }
        if buffering < 0 {
            let block_size = getattr(rt, raw, "_blksize")?;
            buffering = integer(rt, block_size)?
                .min(8 * 1024 * 1024)
                .max(DEFAULT_BUFFER_SIZE as i64) as i32;
        }
        if buffering == 0 {
            if parsed.binary {
                return Ok(raw);
            }
            return Err(rt.raise(Exc::ValueError, "can't have unbuffered text I/O"));
        }
        let class = if parsed.updating {
            &BUFFERED_RANDOM
        } else if parsed.primary == Some('r') {
            &BUFFERED_READER
        } else {
            &BUFFERED_WRITER
        };
        let capacity = int::from_i64(rt, i64::from(buffering))?;
        let binary = construct(rt, class, &[raw, capacity])?;
        owned = binary;
        if parsed.binary {
            return Ok(binary);
        }
        let encoding = choose_encoding(rt, encoding, 2)?;
        let text = construct(
            rt,
            &TEXT_IO_WRAPPER,
            &[
                binary,
                encoding,
                errors,
                newline,
                Value::from_bool(line_buffering),
            ],
        )?;
        owned = text;
        setattr(rt, text, "mode", mode)?;
        Ok(text)
    })();
    if result.is_err() {
        let exception = rt.take_exception();
        if call_method(rt, owned, "close", &[]).is_err() {
            rt.clear_exception();
        }
        return Err(rt.raise_value(exception));
    }
    result
}

fn open_code(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [path] = bind(rt, "open_code", args, names, ["path"], 1, 1)?;
    if !rt.has_type_flags(path, TypeFlags::STR_SUBCLASS) {
        let actual = if path.is_none() {
            "None".to_owned()
        } else {
            rt.type_name(path).to_string()
        };
        return Err(rt.raise(
            Exc::TypeError,
            format!("open_code() argument 'path' must be str, not {actual}"),
        ));
    }
    let mode = string::from_str(rt, "rb")?;
    open(rt, Value::NONE, &[path, mode], Value::NONE)
}

fn flag(rt: &mut Rt, name: &'static str) -> PyResult<bool> {
    let Some(flags) = crate::sys::get(rt, "flags")? else {
        return Ok(false);
    };
    let name = intern::intern_static(rt, name)?;
    match attribute::getattr_opt(rt, flags, name)? {
        Some(value) => number::truthy(rt, value),
        None => Ok(false),
    }
}

fn choose_encoding(rt: &mut Rt, encoding: Value, stacklevel: usize) -> PyResult<Value> {
    if !encoding.is_none() {
        return Ok(encoding);
    }
    if flag(rt, "warn_default_encoding")? {
        // SAFETY: all native I/O functions receive their current VmThread runtime.
        let vm = unsafe { VmThread::from_rt(rt) };
        let category = vm.rt.ty(BuiltinType::EncodingWarning).value(&vm.rt);
        vm.warn(category, "'encoding' argument not specified", stacklevel)?;
    }
    let encoding = if flag(rt, "utf8_mode")? {
        "utf-8"
    } else {
        "locale"
    };
    intern::intern_static(rt, encoding)
}

fn text_encoding(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let stacklevel = if args.len() == 1 {
        2
    } else {
        fd::descriptor(rt, args[1])?.max(0) as usize
    };
    choose_encoding(rt, args[0], stacklevel)
}
