//! The `print`/`input` builtins and startup of the real `_io` standard streams.

use crate::{module, sys};
use abi::Value;
use objects::string::Str;
use objects::{
    Exc, Gc, MethodDef, Name, NativeFn, PyResult, Rt, TypeFlags, attribute, attrs, bytes, call, int,
    intern, number, repr, string, tuple,
};
use vm::VmThread;

static PRINT: MethodDef = MethodDef::method("print", NativeFn::Keywords(print))
    .with_trace(trace_print)
    .with_probe(probe_print)
    .with_trace_plan(objects::typeobj::TracePlan {
        keyword: "file",
        write: crate::stdlib::io::exact_write_plan,
    });
static INPUT: MethodDef = MethodDef::method("input", NativeFn::Keywords(input));

/// Installs the dedicated flush hook, which runs after shutdown finalizers.
pub fn register_stdio_flush(vm: &mut VmThread) {
    crate::stdlib::io::register_stdio_flush(vm);
}

/// Sets `LC_CTYPE` from the environment, installs the interactive loop's line editor hook,
/// the real `_io` process streams and the print/input/open builtins.
pub fn install(vm: &mut VmThread, builtins: Value) -> PyResult<()> {
    crate::stdlib::locale::startup_locale(vm);
    #[cfg(not(target_os = "emscripten"))]
    let _ = vm::program::LINE_EDITOR.set(interactive_line);
    let file_keyword = intern::intern_static(&mut vm.rt, "file")?;
    vm.rt.shared_mut().consts.print_file_keyword = file_keyword;
    module::native(&mut vm.rt, builtins, &PRINT)?;
    module::native(&mut vm.rt, builtins, &INPUT)?;
    crate::stdlib::io::install_builtins_open(vm, builtins)?;
    crate::stdlib::io::install_standard_streams(vm)
}

/// Constructs the UTF-8 encoding error used by source compilation.
pub fn encode_error(rt: &mut Rt, object: Value, index: usize) -> objects::Raised {
    let result = (|| {
        let encoding = string::from_str(rt, "utf-8")?;
        let reason = string::from_str(rt, "surrogates not allowed")?;
        let start = int::from_i64(rt, index as i64)?;
        let end = int::from_i64(rt, index as i64 + 1)?;
        let args = tuple::from_slice(rt, &[encoding, object, start, end, reason])?;
        Ok(rt.raise(Exc::UnicodeEncodeError, objects::ErrArg::Args(args)))
    })();
    result.unwrap_or_else(|error| error)
}
/// Calls an ordinary Python method by its static name. A method found on the type and not
/// shadowed by the instance is called with `object` prepended, without binding it (CPython's
/// `PyObject_VectorcallMethod`).
pub fn call_method(
    rt: &mut Rt,
    object: Value,
    name: &'static str,
    args: &[Value],
) -> PyResult<Value> {
    let key = match name {
        "flush" => rt.name(Name::Flush),
        "close" => rt.name(Name::Close),
        _ => intern::intern_static(rt, name)?,
    };
    if let attrs::MethodPlan::Method {
        type_version,
        function,
        shadow,
    } = attrs::probe_method(rt, object, key)?
        && attrs::method_hit(rt, object, type_version, shadow)
    {
        return call::call_method_value(rt, function, object, args, Value::NONE);
    }
    let method = attribute::getattr(rt, object, key)?;
    call::call(rt, method, args, Value::NONE)
}

/// Resolve each write separately: a sink may replace its method between calls.
fn print_write(rt: &mut Rt, file: Value, text: Value) -> PyResult<Value> {
    if let Some(result) = crate::stdlib::io::exact_write(rt, file, text) {
        return result;
    }
    call_method(rt, file, "write", &[text])
}

fn print(rt: &mut Rt, _: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let names = Gc::<tuple::Tuple>::downcast(kwnames);
    let count = names.map_or(0, tuple::len);
    let positional = args.len() - count;
    let mut sep = Value::NONE;
    let mut end = Value::NONE;
    let mut file = Value::NONE;
    let mut force_flush = Value::FALSE;
    for i in 0..count {
        let key = tuple::item(names.expect("keywords"), i);
        let target = if key == rt.shared().consts.print_file_keyword {
            &mut file
        } else if module::name_is(key, "sep") {
            &mut sep
        } else if module::name_is(key, "end") {
            &mut end
        } else if module::name_is(key, "file") {
            &mut file
        } else if module::name_is(key, "flush") {
            &mut force_flush
        } else {
            let name = Gc::<Str>::downcast(key).expect("keyword str");
            return Err(rt.raise(
                Exc::TypeError,
                format!("print() got an unexpected keyword argument '{}'", *name),
            ));
        };
        *target = args[positional + i];
    }
    let flush = if force_flush.is_bool() {
        force_flush.as_bool()
    } else {
        number::truthy(rt, force_flush)?
    };
    if file.is_none() {
        file = sys::get(rt, "stdout")?
            .ok_or_else(|| rt.raise(Exc::RuntimeError, "lost sys.stdout"))?;
    }
    if file.is_none() {
        return Ok(Value::NONE);
    }
    for (name, value) in [("sep", sep), ("end", end)] {
        if !value.is_none() && !rt.has_type_flags(value, TypeFlags::STR_SUBCLASS) {
            return Err(rt.raise(
                Exc::TypeError,
                format_args!(
                    "{name} must be None or a string, not {}",
                    rt.type_name(value)
                ),
            ));
        }
    }
    if sep.is_none() {
        sep = rt.shared().consts.latin1_chars[32];
    }
    if end.is_none() {
        end = rt.shared().consts.latin1_chars[10];
    }
    if !flush
        && let [text] = args[..positional]
        && let (Some(text), Some(end)) = (Gc::<Str>::exact(text), Gc::<Str>::exact(end))
        && let Some(result) = crate::stdlib::io::exact_write_pair(rt, file, text, end)
    {
        return result;
    }
    for (index, &arg) in args[..positional].iter().enumerate() {
        if index != 0 {
            print_write(rt, file, sep)?;
        }
        let text = repr::to_str(rt, arg)?;
        print_write(rt, file, text)?;
    }
    print_write(rt, file, end)?;
    if flush {
        call_method(rt, file, "flush", &[])?;
    }
    Ok(Value::NONE)
}
/// The text and the sink of a `print` call its trace body takes: one exact str, written to
/// `sys.stdout` or to the value of a lone `file=` keyword. Nothing is pending afterwards.
fn traced_print(rt: &mut Rt, args: &[Value], names: Value) -> Option<(Gc<Str>, Value)> {
    let (text, file) = match *args {
        [text] if names.is_none() => {
            let Ok(file) = sys::get(rt, "stdout") else {
                rt.clear_exception();
                return None;
            };
            (text, file?)
        }
        [text, file] => {
            let keys = Gc::<tuple::Tuple>::exact(names)?;
            let &[key] = tuple::as_slice(&keys) else {
                return None;
            };
            if key != rt.shared().consts.print_file_keyword && !module::name_is(key, "file") {
                return None;
            }
            (text, file)
        }
        _ => return None,
    };
    Some((Gc::<Str>::exact(text)?, file))
}

/// `print(text)` and `print(text, file=f)` for a trace: the two appends of the direct sink
/// path ([`crate::stdlib::io::exact_write_pair`]), or nothing.
fn trace_print(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> Option<PyResult<Value>> {
    let (text, file) = traced_print(rt, args, names)?;
    let end = Gc::<Str>::exact(rt.shared().consts.latin1_chars[10])?;
    crate::stdlib::io::exact_write_pair(rt, file, text, end)
}

/// The probe of [`trace_print`]: the same shape, and a sink that would take the text now.
fn probe_print(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> bool {
    let Some((text, file)) = traced_print(rt, args, names) else {
        return false;
    };
    Gc::<Str>::exact(rt.shared().consts.latin1_chars[10])
        .is_some_and(|end| crate::stdlib::io::exact_pair_fits(rt, file, text, end))
}

fn stream_fileno(rt: &mut Rt, stream: Value) -> PyResult<Option<i64>> {
    let Ok(value) = call_method(rt, stream, "fileno", &[]) else {
        rt.clear_exception();
        return Ok(None);
    };
    let value = number::index(rt, value)?;
    objects::int::to_i64(value).map(Some).ok_or_else(|| {
        rt.raise(
            Exc::OverflowError,
            "Python int too large to convert to C long",
        )
    })
}

fn terminal_codec(rt: &mut Rt, stream: Value, name: &'static str) -> PyResult<Option<Value>> {
    let key = intern::intern_static(rt, name)?;
    let Ok(value) = attribute::getattr(rt, stream, key) else {
        rt.clear_exception();
        return Ok(None);
    };
    let Some(text) = Gc::<Str>::downcast(value) else {
        return Ok(None);
    };
    for (index, point) in string::code_points(text).enumerate() {
        if char::from_u32(point).is_none() {
            return Err(encode_error(rt, value, index));
        }
    }
    Ok(Some(value))
}

fn terminal_io_error(rt: &mut Rt, error: std::io::Error) -> objects::Raised {
    crate::stdlib::posix::fd::raise_errno(
        rt,
        error.raw_os_error().unwrap_or(libc::EIO),
        Value::NONE,
    )
}

/// The interactive loop's [`vm::program::LineEditor`]: the `readline` module's line editor,
/// once it is installed and both standard streams are terminals (CPython's `PyOS_Readline`).
#[cfg(not(target_os = "emscripten"))]
fn interactive_line(vm: &mut VmThread, prompt: &str) -> Option<PyResult<Vec<u8>>> {
    use std::io::IsTerminal;

    if !capi::pyos::line_editor_installed()
        || !capi::is_bound(&vm.rt)
        || !std::io::stdin().is_terminal()
        || !std::io::stdout().is_terminal()
    {
        return None;
    }
    let prompt = std::ffi::CString::new(prompt).ok()?;
    Some(capi::pyos::read_terminal_line(&mut vm.rt, &prompt))
}

fn terminal_readline(
    rt: &mut Rt,
    stdin: Value,
    stdout: Value,
    prompt: Option<Value>,
) -> PyResult<Option<Value>> {
    use std::io::{BufRead, IsTerminal, Write};

    if stream_fileno(rt, stdin)? != Some(0) || !std::io::stdin().is_terminal() {
        return Ok(None);
    }
    if stream_fileno(rt, stdout)? != Some(1) || !std::io::stdout().is_terminal() {
        return Ok(None);
    }
    let Some(input_encoding) = terminal_codec(rt, stdin, "encoding")? else {
        return Ok(None);
    };
    let Some(input_errors) = terminal_codec(rt, stdin, "errors")? else {
        return Ok(None);
    };
    if call_method(rt, stdout, "flush", &[]).is_err() {
        rt.clear_exception();
    }
    let mut encoded = Vec::new();
    if let Some(prompt) = prompt {
        let Some(output_encoding) = terminal_codec(rt, stdout, "encoding")? else {
            return Ok(None);
        };
        let Some(output_errors) = terminal_codec(rt, stdout, "errors")? else {
            return Ok(None);
        };
        let prompt = repr::to_str(rt, prompt)?;
        let prompt = Gc::<Str>::downcast(prompt).expect("str result");
        encoded = string::encode(rt, prompt, output_encoding, output_errors)?;
        if encoded.contains(&0) {
            return Err(rt.raise(
                Exc::ValueError,
                "input: prompt string cannot contain null characters",
            ));
        }
    }
    #[cfg(not(target_os = "emscripten"))]
    if capi::pyos::line_editor_installed() && capi::is_bound(rt) {
        let prompt = std::ffi::CString::new(encoded).expect("the prompt has no NUL byte");
        let mut data = capi::pyos::read_terminal_line(rt, &prompt)?;
        if data.is_empty() {
            return Err(rt.raise(Exc::EOFError, objects::ErrArg::Empty));
        }
        data.pop();
        if data.last() == Some(&b'\r') {
            data.pop();
        }
        return bytes::decode(rt, &data, input_encoding, input_errors).map(Some);
    }
    if prompt.is_some() {
        let mut output = std::io::stdout().lock();
        output
            .write_all(&encoded)
            .map_err(|error| terminal_io_error(rt, error))?;
        output
            .flush()
            .map_err(|error| terminal_io_error(rt, error))?;
    }
    let mut data = Vec::new();
    std::io::stdin()
        .lock()
        .read_until(b'\n', &mut data)
        .map_err(|error| terminal_io_error(rt, error))?;
    if data.is_empty() {
        return Err(rt.raise(Exc::EOFError, objects::ErrArg::Empty));
    }
    if data.last() == Some(&b'\n') {
        data.pop();
        if data.last() == Some(&b'\r') {
            data.pop();
        }
    }
    bytes::decode(rt, &data, input_encoding, input_errors).map(Some)
}

fn input(rt: &mut Rt, _: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    if !kwnames.is_none() && tuple::len(Gc::<tuple::Tuple>::downcast(kwnames).expect("names")) != 0
    {
        return Err(rt.raise(Exc::TypeError, "input() takes no keyword arguments"));
    }
    if args.len() > 1 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("input expected at most 1 argument, got {}", args.len()),
        ));
    }
    let stdin = sys::get(rt, "stdin")?
        .filter(|v| !v.is_none())
        .ok_or_else(|| rt.raise(Exc::RuntimeError, "lost sys.stdin"))?;
    let stdout = sys::get(rt, "stdout")?
        .filter(|v| !v.is_none())
        .ok_or_else(|| rt.raise(Exc::RuntimeError, "lost sys.stdout"))?;
    let stderr = sys::get(rt, "stderr")?
        .filter(|v| !v.is_none())
        .ok_or_else(|| rt.raise(Exc::RuntimeError, "lost sys.stderr"))?;
    let prompt = args.first().copied().unwrap_or(Value::NONE);
    sys::audit(
        // SAFETY: builtins run with the enclosing interpreter's runtime.
        unsafe { VmThread::from_rt(rt) },
        "builtins.input",
        &[prompt],
    )?;
    if call_method(rt, stderr, "flush", &[]).is_err() {
        rt.clear_exception();
    }
    if let Some(result) = terminal_readline(rt, stdin, stdout, args.first().copied())? {
        sys::audit(
            // SAFETY: builtins run with the enclosing interpreter's runtime.
            unsafe { VmThread::from_rt(rt) },
            "builtins.input/result",
            &[result],
        )?;
        return Ok(result);
    }
    if let Some(&prompt) = args.first() {
        let prompt = repr::to_str(rt, prompt)?;
        call_method(rt, stdout, "write", &[prompt])?;
    }
    if call_method(rt, stdout, "flush", &[]).is_err() {
        rt.clear_exception();
    }
    let line = call_method(rt, stdin, "readline", &[])?;
    if rt.has_type_flags(line, TypeFlags::BYTES_SUBCLASS) {
        let mut data = bytes::as_vec(line).expect("bytes contents");
        if data.is_empty() {
            return Err(rt.raise(Exc::EOFError, "EOF when reading a line"));
        }
        if data.last() == Some(&b'\n') {
            data.pop();
        }
        return bytes::from_bytes(rt, &data);
    }
    let text = Gc::<Str>::downcast(line)
        .ok_or_else(|| rt.raise(Exc::TypeError, "object.readline() returned non-string"))?;
    let mut points: Vec<u32> = string::code_points(text).collect();
    if points.is_empty() {
        return Err(rt.raise(Exc::EOFError, "EOF when reading a line"));
    }
    if points.last() == Some(&10) {
        points.pop();
    }
    string::from_code_points(rt, &points)
}
