//! The `print`/`input` builtins and startup of the real `_io` standard streams.

use crate::{module, sys};
use abi::Value;
use objects::string::Str;
use objects::{
    Exc, Gc, MethodDef, Name, NativeFn, PyResult, Rt, TypeFlags, attribute, attrs, bytes, call, dict,
    int, intern, number, repr, string, tuple,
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

/// Installs the print/input/open builtins and, unless a heap image is being captured,
/// [`install_process_state`] (while capturing, only the `_io` stream classes).
pub fn install(vm: &mut VmThread, builtins: Value) -> PyResult<()> {
    let file_keyword = intern::intern_static(&mut vm.rt, "file")?;
    vm.rt.shared_mut().consts.print_file_keyword = file_keyword;
    let write_name = intern::intern_static(&mut vm.rt, "write")?;
    vm.rt.shared_mut().consts.write_name = write_name;
    module::native(&mut vm.rt, builtins, &PRINT)?;
    module::native(&mut vm.rt, builtins, &INPUT)?;
    crate::stdlib::io::install_builtins_open(vm, builtins)?;
    if vm::image::capturing() {
        // The `_io` classes belong in the image; the stream objects come after it.
        return crate::stdlib::io::install_stream_types(vm);
    }
    install_process_state(vm)
}

/// The process-bound part of [`install`], which a heap image (ADR 0213) cannot hold:
/// installs the hook that sets `LC_CTYPE` from the environment on first need
/// (`vm::program::CTYPE_LOCALE`), the direct standard stream write JavaScript's console uses
/// (`vm::program::STDIO_WRITE`), the interactive loop's line editor hook and the real `_io`
/// process streams (their descriptors, terminal modes and encodings belong to this process).
pub fn install_process_state(vm: &mut VmThread) -> PyResult<()> {
    let _ = vm::program::CTYPE_LOCALE.set(crate::stdlib::locale::startup_locale);
    #[cfg(unix)]
    let _ = vm::program::STDIO_WRITE.set(crate::stdlib::io::write_direct);
    #[cfg(not(target_os = "emscripten"))]
    let _ = vm::program::LINE_EDITOR.set(interactive_line);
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
    let (function, receiver) = attrs::method_lookup(rt, object, key)?;
    if receiver == Value::NO_SELF {
        call::call(rt, function, args, Value::NONE)
    } else {
        call::call_method_value(rt, function, receiver, args, Value::NONE)
    }
}

/// `sys.stdout` for `print`, `None` when `sys` has none. While the `sys` namespace's keys are
/// unchanged (rebinding `sys.stdout` changes the value, not the keys), the entry found last
/// time still holds it, so the call reads that entry instead of hashing the name again.
fn sys_stdout(rt: &mut Rt) -> PyResult<Option<Value>> {
    // SAFETY: all builtin native functions receive the runtime of their VmThread.
    let sys = unsafe { VmThread::from_rt(rt) }.sys_module();
    let Some(namespace) = Gc::<vm::module::Module>::downcast(sys).map(vm::module::namespace) else {
        return sys::get(rt, "stdout");
    };
    let (version, index) = rt.shared().consts.stdout_entry;
    if version != 0 && namespace.keys_version.get() == version {
        // SAFETY: `index` was found by `str_entry_index` under this nonzero keys version,
        // which still matches.
        return Ok(Some(unsafe { dict::value_at(namespace, index) }));
    }
    let key = intern::intern_static(rt, "stdout")?;
    let found = Gc::<Str>::exact(key).and_then(|key| dict::str_entry_index(namespace, key));
    let Some(index) = found else {
        return sys::get(rt, "stdout");
    };
    let version = dict::keys_version(rt, namespace);
    rt.shared_mut().consts.stdout_entry = (version, index);
    // SAFETY: `str_entry_index` just found `index` in this unchanged table.
    Ok(Some(unsafe { dict::value_at(namespace, index) }))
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
        file = sys_stdout(rt)?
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
    if let Some(pieces) = PrintPieces::new(&args[..positional], sep, end)
        && let Some(result) = write_pieces(rt, file, &pieces, true)
    {
        result?;
        if flush {
            call_method(rt, file, "flush", &[])?;
        }
        return Ok(Value::NONE);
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
/// The pieces of one `print` call when every positional argument is an exact `str` of ASCII
/// text or an immediate `int`, `float`, `bool` or `None`, and `sep` and `end` are exact ASCII
/// strings: their text is known without running Python (no `__str__` can interleave with the
/// writes), and is the same bytes in every native codec.
pub(crate) struct PrintPieces<'a> {
    args: &'a [Value],
    sep: Gc<Str>,
    end: Gc<Str>,
    /// The bytes of the exact strings among `args`, `sep` and `end`, plus
    /// [`PrintPieces::FORMATTED_MAX`] for each other argument.
    bound: usize,
}

impl<'a> PrintPieces<'a> {
    /// The longest spelling of an immediate int (`-1152921504606846976`) or of a float
    /// (`-2.2250738585072014e-308`).
    const FORMATTED_MAX: usize = 24;

    /// The pieces of `print(*args, sep=sep, end=end)`, or `None` when an argument needs
    /// `str()` (or is not ASCII) or `sep`/`end` is not an exact ASCII string.
    #[inline]
    pub(crate) fn new(args: &'a [Value], sep: Value, end: Value) -> Option<Self> {
        let ascii = |value: Value| {
            Gc::<Str>::exact(value).filter(|&text| {
                string::is_ascii(text) && string::narrow_units(&text).is_some()
            })
        };
        let (sep, end) = (ascii(sep)?, ascii(end)?);
        let mut bound = string::len(end)
            .checked_add(string::len(sep).checked_mul(args.len().saturating_sub(1))?)?;
        for &arg in args {
            let len = if arg.is_int() || arg.is_float() || arg.is_bool() || arg.is_none() {
                Self::FORMATTED_MAX
            } else {
                string::len(ascii(arg)?)
            };
            bound = bound.checked_add(len)?;
        }
        Some(Self {
            args,
            sep,
            end,
            bound,
        })
    }

    /// An upper bound on the bytes [`PrintPieces::emit`] produces.
    pub(crate) fn bound(&self) -> usize {
        self.bound
    }

    /// Whether any piece holds `\n` or `\r` (a line-buffered sink then flushes).
    pub(crate) fn has_line_break(&self) -> bool {
        let breaks = |text: Gc<Str>| {
            string::narrow_units(&text)
                .is_some_and(|units| units.iter().any(|&unit| matches!(unit, b'\n' | b'\r')))
        };
        breaks(self.end)
            || (self.args.len() > 1 && breaks(self.sep))
            || self.args.iter().any(|&arg| Gc::<Str>::exact(arg).is_some_and(breaks))
    }

    /// Appends the bytes of [`PrintPieces::emit`] to `out`, whose spare capacity the caller
    /// has made at least [`PrintPieces::bound`] bytes: one length update, no growth checks.
    #[inline]
    pub(crate) fn append_to(&self, out: &mut Vec<u8>) {
        let start = out.len();
        assert!(out.capacity() - start >= self.bound, "print pieces need their bound reserved");
        let limit = start + self.bound;
        let base = out.as_mut_ptr();
        let mut at = start;
        self.emit(|piece| {
            assert!(piece.len() <= limit - at, "print piece beyond its bound");
            // SAFETY: `at + piece.len() <= limit <= out.capacity()`, and `piece` (string or
            // stack bytes) does not overlap the vector's spare capacity.
            unsafe {
                // One-byte pieces (the default `sep` and `end`) skip the copy call.
                if let [byte] = *piece {
                    base.add(at).write(byte);
                } else {
                    core::ptr::copy_nonoverlapping(piece.as_ptr(), base.add(at), piece.len());
                }
            }
            at += piece.len();
        });
        // SAFETY: every byte in `start..at` was written above.
        unsafe { out.set_len(at) };
    }

    /// Passes each piece's ASCII bytes to `out`, in the order of the `write` calls of
    /// CPython's `print`: the arguments separated by `sep`, then `end`.
    #[inline]
    pub(crate) fn emit(&self, mut out: impl FnMut(&[u8])) {
        let sep = string::narrow_units(&self.sep).expect("validated ASCII sep");
        for (index, &arg) in self.args.iter().enumerate() {
            if index != 0 {
                out(sep);
            }
            if arg.is_int() {
                let mut digits = [0u8; Self::FORMATTED_MAX];
                let value = arg.as_int();
                let mut magnitude = value.unsigned_abs();
                let mut at = digits.len();
                loop {
                    at -= 1;
                    digits[at] = b'0' + (magnitude % 10) as u8;
                    magnitude /= 10;
                    if magnitude == 0 {
                        break;
                    }
                }
                if value < 0 {
                    at -= 1;
                    digits[at] = b'-';
                }
                out(&digits[at..]);
            } else if arg.is_float() {
                objects::float::with_repr(arg.as_f64(), |text| out(text.as_bytes()));
            } else if arg.is_bool() {
                out(if arg.as_bool() { b"True" } else { b"False" });
            } else if arg.is_none() {
                out(b"None");
            } else {
                let text = Gc::<Str>::exact(arg).expect("validated exact str");
                out(string::narrow_units(&text).expect("validated ASCII str"));
            }
        }
        out(string::narrow_units(&self.end).expect("validated ASCII end"));
    }
}

/// Writes `pieces` to an exact native text sink (a `TextIOWrapper` or a `StringIO`) as
/// their separate `write` calls would, or `None` with nothing written when the sink needs
/// its ordinary `write` calls. `may_flush` admits write-through and line-buffered wrappers,
/// whose flush may run Python: one `print` then reaches the binary layer in one write.
fn write_pieces(
    rt: &mut Rt,
    file: Value,
    pieces: &PrintPieces<'_>,
    may_flush: bool,
) -> Option<PyResult<Value>> {
    crate::stdlib::io::exact_write_print(rt, file, pieces, may_flush)
        .or_else(|| crate::stdlib::io::string_io_print(rt, file, pieces))
}

/// The text and the sink of the commonest `print` call a trace body takes: one exact str,
/// written to `sys.stdout` or to the value of a lone `file=` keyword, with the default `sep`
/// and `end`. [`trace_print`] tries it before the general [`traced_print`].
fn traced_pair(rt: &mut Rt, args: &[Value], names: Value) -> Option<(Gc<Str>, Value)> {
    match *args {
        [text] if names.is_none() => {
            let text = Gc::<Str>::exact(text)?;
            let Ok(file) = sys_stdout(rt) else {
                rt.clear_exception();
                return None;
            };
            Some((text, file?))
        }
        [text, file] => {
            let keys = Gc::<tuple::Tuple>::exact(names)?;
            let &[key] = tuple::as_slice(&keys) else {
                return None;
            };
            if key != rt.shared().consts.print_file_keyword && !module::name_is(key, "file") {
                return None;
            }
            Some((Gc::<Str>::exact(text)?, file))
        }
        _ => None,
    }
}

/// The positional arguments, `sep`, `end` and sink of a `print` call its trace body takes:
/// keywords among `sep`, `end` and `file` (a `flush` keyword declines), the sink defaulting
/// to `sys.stdout`.
fn traced_print<'a>(
    rt: &mut Rt,
    args: &'a [Value],
    names: Value,
) -> Option<(PrintPieces<'a>, Value)> {
    let keys = Gc::<tuple::Tuple>::exact(names);
    if keys.is_none() && !names.is_none() {
        return None;
    }
    let count = keys.map_or(0, tuple::len);
    let positional = args.len().checked_sub(count)?;
    let mut sep = Value::NONE;
    let mut end = Value::NONE;
    let mut file = Value::NONE;
    for (index, &value) in args[positional..].iter().enumerate() {
        let key = tuple::item(keys.expect("keywords"), index);
        if key == rt.shared().consts.print_file_keyword || module::name_is(key, "file") {
            file = value;
        } else if module::name_is(key, "sep") {
            sep = value;
        } else if module::name_is(key, "end") {
            end = value;
        } else {
            return None;
        }
    }
    if sep.is_none() {
        sep = rt.shared().consts.latin1_chars[32];
    }
    if end.is_none() {
        end = rt.shared().consts.latin1_chars[10];
    }
    let pieces = PrintPieces::new(&args[..positional], sep, end)?;
    if file.is_none() {
        let Ok(stdout) = sys_stdout(rt) else {
            rt.clear_exception();
            return None;
        };
        file = stdout.filter(|stdout| !stdout.is_none())?;
    }
    Some((pieces, file))
}

/// `print(...)` for a trace: one exact str through the two appends of the direct sink path
/// ([`crate::stdlib::io::exact_write_pair`]), otherwise when [`PrintPieces`] takes its
/// arguments and the sink appends them without a flush ([`write_pieces`]), or nothing.
fn trace_print(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> Option<PyResult<Value>> {
    if let Some((text, file)) = traced_pair(rt, args, names)
        && let Some(end) = Gc::<Str>::exact(rt.shared().consts.latin1_chars[10])
        && let Some(result) = crate::stdlib::io::exact_write_pair(rt, file, text, end)
    {
        return Some(result);
    }
    let (pieces, file) = traced_print(rt, args, names)?;
    write_pieces(rt, file, &pieces, false)
}

/// The probe of [`trace_print`]: the same shape, and a sink that would take the pieces now.
fn probe_print(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> bool {
    if let Some((text, file)) = traced_pair(rt, args, names)
        && let Some(end) = Gc::<Str>::exact(rt.shared().consts.latin1_chars[10])
        && crate::stdlib::io::exact_pair_fits(rt, file, text, end)
    {
        return true;
    }
    let Some((pieces, file)) = traced_print(rt, args, names) else {
        return false;
    };
    crate::stdlib::io::exact_print_fits(rt, file, &pieces)
        || crate::stdlib::io::string_io_print_fits(rt, file, &pieces)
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
