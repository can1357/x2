//! Scope-sensitive builtins, imports, class construction and dynamic compilation.
//!
//! AST type-comment limit: `PyCF_TYPE_COMMENTS` is accepted, but the frontend cannot
//! preserve source type comments or type-ignore directives in AST objects. When that
//! flag is requested, comment-free source produces `type_comment=None` and empty
//! `type_ignores`; source containing type comments raises the AST bridge's explicit
//! `ValueError`. Without the flag, such comments remain ordinary ignored comments.

use core::hint::cold_path;
use std::borrow::Cow;

use abi::{FUNC_SLOT, Value};
use frontend::{SyntaxError, ast::Mode};
use objects::dict::Dict;
use objects::string::Str;
use objects::{
    Exc, Gc, MethodDef, NativeFn, PyResult, Rt, Slot, attribute, bytes, call, container, descr,
    dict, intern, list, number, string, tuple,
};
use vm::{
    VmThread, call as vmcall,
    code::Code,
    frame,
    function::{self, FunctionField},
    traceback,
};

use crate::module;

static COMPILE: MethodDef = MethodDef::method("compile", NativeFn::Keywords(compile));
static EXEC: MethodDef = MethodDef::method("exec", NativeFn::Keywords(exec));

static METHODS: &[MethodDef] = &[
    MethodDef::method("globals", NativeFn::NoArgs(globals)),
    MethodDef::method("locals", NativeFn::NoArgs(locals)),
    MethodDef::method(
        "vars",
        NativeFn::Positional {
            min: 0,
            max: 1,
            f: vars,
        },
    ),
    MethodDef::method(
        "dir",
        NativeFn::Positional {
            min: 0,
            max: 1,
            f: dir,
        },
    ),
    MethodDef::method("__build_class__", NativeFn::Keywords(build_class)),
    MethodDef::method("__import__", NativeFn::Keywords(vm::import::import_builtin)),
    MethodDef::method(
        "__lazy_import__",
        NativeFn::Keywords(vm::import::lazy_import_builtin),
    ),
];

static EVAL: MethodDef = MethodDef::method("eval", NativeFn::Keywords(eval));

pub fn install(vm: &mut VmThread, builtins: Value) -> PyResult<()> {
    for def in METHODS.iter().chain([&COMPILE, &EXEC, &EVAL]) {
        module::native(&mut vm.rt, builtins, def)?;
    }
    Ok(())
}
/// The namespace `globals()` and `locals()` report with no Python frame: a new dict, except in
/// a subinterpreter, where CPython uses the globals of the running `__main__`
/// (`_PyEval_GetGlobalsFromRunningMain`; `_interpreters.call` calls with no frame, ADR 0089).
fn frameless_namespace(rt: &mut Rt) -> PyResult<Value> {
    // SAFETY: builtins receive the `Rt` prefix of their `VmThread`.
    let vm = unsafe { VmThread::from_rt(rt) };
    if !vm::interpreters::is_main(vm)
        && let Some(modules) = Gc::<Dict>::exact(vm.modules())
    {
        let key = intern::intern_static(&mut vm.rt, "__main__")?;
        if let Some(main) = dict::lookup(&mut vm.rt, modules, key)?
            && let Some(module) = Gc::<vm::module::Module>::downcast(main)
        {
            return Ok(vm::module::namespace(module).value(&vm.rt));
        }
    }
    dict::new(&mut vm.rt)
}

fn globals(rt: &mut Rt, _: Value) -> PyResult<Value> {
    // SAFETY: the published frame is complete; sentinel has a zero function word.
    let value = unsafe { frame::header(rt.thread().base, FUNC_SLOT) };
    if value.to_bits() == 0 {
        return frameless_namespace(rt);
    }
    // SAFETY: the non-sentinel frame contains an exact Function.
    Ok(unsafe { function::frame_function(value) }.globals())
}
fn locals(rt: &mut Rt, _: Value) -> PyResult<Value> {
    let base = rt.thread().base;
    // SAFETY: base identifies a complete frame or the bottom sentinel.
    if unsafe { frame::header(base, FUNC_SLOT) }.to_bits() == 0 {
        return frameless_namespace(rt);
    }
    // SAFETY: called in VmThread with a published complete frame.
    unsafe { traceback::frame_locals(VmThread::from_rt(rt), base) }
}
fn vars(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let Some(&object) = args.first() else {
        return locals(rt, Value::NONE);
    };
    let name = rt.name(objects::Name::Dict);
    match attribute::getattr(rt, object, name) {
        Ok(value) => Ok(value),
        Err(_) if rt.catch(Exc::AttributeError) => Err(rt.raise(
            Exc::TypeError,
            "vars() argument must have __dict__ attribute",
        )),
        Err(error) => Err(error),
    }
}
fn dir(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    if let Some(&object) = args.first() {
        return crate::functions::dir_object(rt, object);
    }
    let namespace = locals(rt, Value::NONE)?;
    // `PyMapping_Keys`: only an exact dict skips its `keys()` method.
    let keys = if Gc::<Dict>::exact(namespace).is_some() {
        container::iter(rt, namespace)?
    } else {
        let name = intern::intern_static(rt, "keys")?;
        let method = attribute::getattr(rt, namespace, name)?;
        let keys = call::call(rt, method, &[], Value::NONE)?;
        container::iter(rt, keys)?
    };
    let result = list::from_slice(rt, &[])?;
    let values = Gc::<list::List>::exact(result).expect("list");
    while let Some(value) = container::next(rt, keys)? {
        list::append(rt, values, value)?;
    }
    let name = intern::intern_static(rt, "sort")?;
    let sort = attribute::getattr(rt, result, name)?;
    call::call(rt, sort, &[], Value::NONE)?;
    Ok(result)
}
fn build_class(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    // SAFETY: builtin receives the enclosing VmThread runtime.
    vm::class::build_class(unsafe { VmThread::from_rt(rt) }, args, names)
}

/// Binds a fixed builtin signature; UNBOUND denotes an omitted argument.
pub fn bind<const N: usize>(
    rt: &mut Rt,
    function: &str,
    args: &[Value],
    names: Value,
    parameters: [&str; N],
    required: usize,
) -> PyResult<[Value; N]> {
    let keywords = Gc::<tuple::Tuple>::downcast(names);
    let count = keywords.map_or(0, tuple::len);
    let positional = args.len() - count;
    if positional > N {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "{function}() takes at most {N} arguments ({} given)",
                args.len()
            ),
        ));
    }
    let mut result = [Value::UNBOUND; N];
    result[..positional].copy_from_slice(&args[..positional]);
    for i in 0..count {
        let name_value = tuple::item(keywords.expect("keywords"), i);
        let Some(index) = parameters.iter().position(|p| {
            module::name_is(name_value, p)
                && !(*p == "source" && matches!(function, "exec" | "eval"))
        }) else {
            let name = Gc::<Str>::downcast(name_value).expect("keyword string");
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "{function}() got an unexpected keyword argument '{}'",
                    *name
                ),
            ));
        };
        if !result[index].is_unbound() {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "argument for {function}() given by name ('{}') and position ({})",
                    parameters[index],
                    index + 1
                ),
            ));
        }
        result[index] = args[positional + i];
    }
    for i in 0..required {
        if result[i].is_unbound() {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "{function}() missing required argument '{}' (pos {})",
                    parameters[i],
                    i + 1
                ),
            ));
        }
    }
    Ok(result)
}
fn ascii_text(text: &Gc<Str>) -> Option<&str> {
    let units = string::narrow_units(text)?;
    if !units.is_ascii() {
        return None;
    }
    // SAFETY: every byte is ASCII.
    Some(unsafe { std::str::from_utf8_unchecked(units) })
}

fn source_bytes(rt: &mut Rt, value: Value, function: &str) -> PyResult<Vec<u8>> {
    if let Some(text) = Gc::<Str>::downcast(value) {
        let mut bytes = Vec::new();
        for (index, point) in string::code_points(text).enumerate() {
            let Some(ch) = char::from_u32(point) else {
                cold_path();
                return Err(crate::io::encode_error(rt, value, index));
            };
            let mut buf = [0; 4];
            bytes.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
        }
        Ok(bytes)
    } else if let Some(data) = bytes::as_vec(value) {
        Ok(data)
    } else {
        // `_Py_SourceAsString`: any other `PyBUF_SIMPLE` buffer; a failed request becomes
        // the same `TypeError` as an unsupported type.
        let data = if objects::buffer::supports(rt, value)? {
            objects::buffer::get(rt, value, objects::buffer::BufferFlags::SIMPLE)
                .and_then(|mut view| view.to_vec())
                .ok()
        } else {
            None
        };
        if let Some(data) = data {
            return Ok(data);
        }
        rt.clear_exception();
        Err(rt.raise(
            Exc::TypeError,
            match function {
                "compile" => "compile() arg 1 must be a string, bytes or AST object",
                "eval" => "eval() arg 1 must be a string, bytes or code object",
                _ => "exec() arg 1 must be a string, bytes or code object",
            },
        ))
    }
}
/// Compiles decoded source, issuing its compile-time warnings with `module` as their module;
/// `Ok(Err(error))` is the `SyntaxError` to raise (a warning the filters turned into one, or
/// the compile error), `Err` any other exception the warnings raised.
fn compile_unit(
    vm: &mut VmThread,
    source: &str,
    filename: &str,
    mode: Mode,
    options: compiler::Options,
    module: Value,
) -> PyResult<Result<compiler::CodeUnit, SyntaxError>> {
    let digits = vm.rt.shared().int_max_str_digits;
    let (result, warnings) = frontend::stack::with_budget(vm.rt.native_stack_budget(), || {
        frontend::with_int_max_str_digits(digits, || {
            compiler::compile_source(source, mode, filename, options)
        })
    });
    let result = match (result, vm::source::named_escape_check(vm)) {
        (Ok(_), Some(error)) => Err(error),
        (result, _) => result,
    };
    Ok(
        match vm::source::warn_compile(vm, &warnings, filename, module, false)? {
            Some(error) => Err(error),
            None => result,
        },
    )
}
fn decode_source<'a>(
    vm: &mut VmThread,
    original: Value,
    raw: &'a [u8],
    filename: &str,
    audit_filename: Value,
) -> PyResult<Cow<'a, str>> {
    // CPython rejects embedded NUL before entering the compiler (and before its audit event).
    if !raw.contains(&0) && crate::sys::has_audit_hooks(vm) {
        let bytes = bytes::from_bytes(&mut vm.rt, raw)?;
        let audit_filename = if Gc::<Str>::downcast(audit_filename).is_some() {
            audit_filename
        } else {
            string::from_str(&mut vm.rt, filename)?
        };
        crate::sys::audit(vm, "compile", &[bytes, audit_filename])?;
    }
    let kind = if Gc::<Str>::downcast(original).is_some() {
        frontend::lex::SourceKind::Unicode
    } else {
        frontend::lex::SourceKind::Bytes
    };
    vm::source::decode_borrowed(vm, raw, filename, kind)
}

enum Inheritance {
    Caller,
    Fresh,
}
fn compiler_options(
    rt: &Rt,
    flags: isize,
    inheritance: Inheritance,
    optimize: isize,
) -> compiler::Options {
    // SAFETY: native builtins see a complete published frame or the bottom sentinel.
    let function = unsafe { frame::header(rt.thread().base, FUNC_SLOT) };
    let inherited = if matches!(inheritance, Inheritance::Fresh) || function.to_bits() == 0 {
        0
    } else {
        // SAFETY: a non-sentinel frame's function word is an exact Function.
        unsafe { function::frame_function(function) }.code().flags()
    };
    let optimize = if optimize == -1 {
        // SAFETY: these compile, eval and exec paths run on a VM-owned runtime.
        let vm = unsafe { VmThread::from_rt_ref(rt) };
        vm::source::compile_options(vm).optimize
    } else {
        optimize as u8
    };
    compiler::Options {
        optimize,
        future_annotations: (flags as u32 | inherited) & 0x1000000 != 0,
        top_level_await: flags & 0x2000 != 0,
        ui_pubsub: false,
    }
}
/// Whether the original `compile(source, filename, "exec")` call can use bundled bytecode.
pub fn can_use_frozen_glue(vm: &VmThread, compile: Value, exec: Value) -> bool {
    !crate::sys::has_audit_hooks(vm)
        && descr::native_def(compile).is_some_and(|def| core::ptr::eq(def, &COMPILE))
        && descr::native_def(exec).is_some_and(|def| core::ptr::eq(def, &EXEC))
        && compiler_options(&vm.rt, 0, Inheritance::Caller, -1) == compiler::Options::default()
        // Under native stack pressure, retain the original compile-time stack checks.
        && vm.rt.native_stack_budget() >= 256 * 1024
}

/// Materializes compiler/parser diagnostics against already-decoded, normalized source text.
pub fn syntax_error_text(
    rt: &mut Rt,
    error: SyntaxError,
    source: &str,
    filename: &str,
    mode: Mode,
) -> objects::Raised {
    if !error.kind.is_syntax() {
        return vm::source::raise_unlocated(rt, &error);
    }
    let class = vm::source::compile_error_class(error.kind);
    if error.line == 0 {
        return rt.raise(class, error.message.to_string());
    }
    let error = vm::source::lexical_message(error, source);
    let result = (|| {
        let line = error.line as usize;
        let start: usize = source
            .split_inclusive('\n')
            .take(line.saturating_sub(1))
            .map(str::len)
            .sum();
        let text = source
            .get(start..)
            .unwrap_or("")
            .split_inclusive('\n')
            .next()
            .unwrap_or("");
        // CPython reads the line of a bracket left open from its tokenizer's buffers, which
        // drop the newline, once the tokenizer has gone past that line.
        let past_line =
            error.message.ends_with("was never closed") && start + text.len() < source.len();
        let text = if error.tokenizer || past_line {
            text.trim_end_matches('\n').to_owned()
        } else if matches!(mode, Mode::Module) && !text.ends_with('\n') {
            format!("{text}\n")
        } else {
            text.to_owned()
        };
        let lo = (error.span.lo as usize).min(source.len());
        let hi = (error.span.hi as usize).min(source.len());
        // CPython reports a stray character after `\` at that character, with no end.
        let after_backslash =
            error.message.as_ref() == "unexpected character after line continuation character";
        let offset = source
            .get(start..lo)
            .map_or(0, xutf::Text::transcoded_len::<u32>)
            + 1
            + usize::from(after_backslash && lo + 1 < source.len());
        let end_offset = source
            .get(start..hi)
            .map_or(offset, |s| xutf::Text::transcoded_len::<u32>(s) + 1);
        let end_offset = if error.message.ends_with("was never closed") || after_backslash {
            0
        } else if error.tokenizer {
            if hi == lo { offset } else { end_offset }
        } else if matches!(mode, Mode::Module) {
            end_offset.max(offset + 1)
        } else {
            end_offset
        };
        // A range ending on a later line: its end line and column there.
        let range = source.get(start..hi).unwrap_or("");
        let range = range.strip_suffix('\n').unwrap_or(range);
        let (end_line, end_offset) = match range.rfind('\n') {
            Some(last) if !error.tokenizer && !error.message.ends_with("was never closed") => (
                line + range[..=last].matches('\n').count(),
                xutf::Text::transcoded_len::<u32>(&range[last + 1..]) + 1,
            ),
            _ => (line, end_offset),
        };
        // The end marker of `single`/`eval` input has no column in CPython: a generic error
        // there is at offset 0, and so is its end (on line 0 for an empty source).
        let at_marker = !matches!(mode, Mode::Module)
            && error.message.as_ref() == "invalid syntax"
            && lo >= source.len();
        // So is a decimal literal over the digit limit.
        let (line, offset, end_line, end_offset) = if at_marker {
            let line = if source.is_empty() { 0 } else { line };
            (line, 0, line, 0)
        } else if error.is_digit_limit() {
            (line, 0, line, 0)
        } else {
            (line, offset, end_line, end_offset)
        };
        // Errors raised after parsing take their line from the file (`PyErr_ProgramTextObject`).
        let text = if error.source_text {
            Some(text)
        } else {
            vm::source::program_text(filename, error.line)
        };
        let filename = string::from_str(rt, filename)?;
        let text = match text {
            Some(text) => string::from_str(rt, &text)?,
            None => Value::NONE,
        };
        let message = string::from_str(rt, &error.message)?;
        let n = |v| Value::int(v as i64).expect("source coordinate");
        let details = tuple::from_slice(
            rt,
            &[
                filename,
                n(line),
                n(offset),
                text,
                n(end_line),
                // CPython reports the end-of-input error with the EOF token's column -1.
                if error.message.as_ref() == "unexpected EOF while parsing" {
                    Value::int(-1).expect("small int")
                } else {
                    n(end_offset)
                },
            ],
        )?;
        let args = tuple::from_slice(rt, &[message, details])?;
        Ok(rt.raise(class, objects::ErrArg::Args(args)))
    })();
    result.unwrap_or_else(|e| e)
}
fn compile(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let keyword_count = Gc::<tuple::Tuple>::downcast(names).map_or(0, tuple::len);
    let positional = args.len() - keyword_count;
    if positional > 6 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("compile() takes at most 6 positional arguments ({positional} given)"),
        ));
    }
    let [
        source,
        filename,
        mode,
        flags,
        dont_inherit,
        optimize,
        feature_version,
        // 3.15: the module compile-time warnings are attributed to (`warn_explicit`).
        module,
    ] = bind(
        rt,
        "compile",
        args,
        names,
        [
            "source",
            "filename",
            "mode",
            "flags",
            "dont_inherit",
            "optimize",
            "_feature_version",
            "module",
        ],
        3,
    )?;
    let filename = if Gc::<Str>::downcast(filename).is_none()
        && !rt.has_type_flags(filename, objects::TypeFlags::BYTES_SUBCLASS)
    {
        let key = intern::intern_static(rt, "__fspath__")?;
        if let Some(path) = attribute::getattr_opt(rt, filename, key)? {
            call::call(rt, path, &[], Value::NONE)?
        } else {
            filename
        }
    } else {
        filename
    };
    abi::rooted(rt, 3, |rt, roots| {
        roots.copy_from_slice(0, &[filename, source, mode]);
        compile_bound(
            rt, source, filename, mode, flags, dont_inherit, optimize, feature_version, module,
        )
    })
}

#[allow(clippy::too_many_arguments)]
fn compile_bound(
    rt: &mut Rt,
    source: Value,
    filename: Value,
    mode: Value,
    flags: Value,
    dont_inherit: Value,
    optimize: Value,
    feature_version: Value,
    module: Value,
) -> PyResult<Value> {
    let filename_object = filename;
    let filename_text = Gc::<Str>::downcast(filename);
    let filename_bytes = Gc::<bytes::Bytes>::downcast(filename);
    let filename = if let Some(text) = filename_text.as_ref() {
        ascii_text(text).map_or_else(|| Cow::Owned(text.to_string()), Cow::Borrowed)
    } else if let Some(data) = filename_bytes.as_ref() {
        String::from_utf8_lossy(bytes::as_bytes(data))
    } else {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "expected str, bytes or os.PathLike object, not {}",
                rt.type_name(filename)
            ),
        ));
    };
    if filename.contains('\0') {
        return Err(rt.raise(Exc::ValueError, "embedded null character"));
    }
    let Some(mode_text) = Gc::<Str>::downcast(mode) else {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "compile() argument 'mode' must be str, not {}",
                rt.type_name(mode)
            ),
        ));
    };
    let flags = if flags.is_unbound() {
        0
    } else {
        let value = number::index(rt, flags)?;
        objects::int::to_i64(value)
            .and_then(|value| i32::try_from(value).ok())
            .ok_or_else(|| {
                rt.raise(
                    Exc::OverflowError,
                    "Python int too large to convert to C int",
                )
            })? as isize
    };
    if flags & !0x1fef610 != 0 {
        return Err(rt.raise(Exc::ValueError, "compile(): unrecognised flags"));
    }
    let ast_output = flags & 0x400 != 0;
    let mode_text = ascii_text(&mode_text)
        .map_or_else(|| Cow::Owned(mode_text.to_string()), Cow::Borrowed);
    let mode = match mode_text.as_ref() {
        "exec" => Mode::Module,
        "eval" => Mode::Expression,
        "single" => Mode::Interactive,
        "func_type" => Mode::FunctionType,
        _ => {
            let message = if ast_output {
                "compile() mode must be 'exec', 'eval', 'single' or 'func_type'"
            } else {
                "compile() mode must be 'exec', 'eval' or 'single'"
            };
            return Err(rt.raise(Exc::ValueError, message));
        }
    };
    if mode == Mode::FunctionType && !ast_output {
        return Err(rt.raise(
            Exc::ValueError,
            "compile() mode 'func_type' requires flag PyCF_ONLY_AST",
        ));
    }
    let dont_inherit = !dont_inherit.is_unbound() && number::truthy(rt, dont_inherit)?;
    let optimize = if optimize.is_unbound() {
        -1
    } else {
        number::index_isize(rt, optimize, Some(Exc::OverflowError))?
    };
    if !(-1..=2).contains(&optimize) {
        return Err(rt.raise(Exc::ValueError, "compile(): invalid optimize value"));
    }
    let inheritance = if dont_inherit {
        Inheritance::Fresh
    } else {
        Inheritance::Caller
    };
    let options = compiler_options(rt, flags, inheritance, optimize);
    let feature_version = if feature_version.is_unbound() {
        -1
    } else {
        let value = number::index(rt, feature_version)?;
        objects::int::to_i64(value)
            .and_then(|value| i32::try_from(value).ok())
            .ok_or_else(|| {
                rt.raise(
                    Exc::OverflowError,
                    "Python int too large to convert to C int",
                )
            })? as isize
    };
    let module = if module.is_unbound() {
        Value::NONE
    } else {
        module
    };
    let source_options = crate::stdlib::ast::SourceOptions {
        mode,
        feature_version,
        optimize: (flags & 0x8000 != 0).then_some(options.optimize),
        type_comments: flags & 0x1000 != 0,
    };
    // SAFETY: builtin runtime is a VmThread runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    if crate::stdlib::ast::is_ast(vm, source) {
        crate::sys::audit(vm, "compile", &[source, Value::NONE])?;
        return if ast_output {
            crate::stdlib::ast::from_object(vm, source, &filename, &source_options)
        } else {
            crate::stdlib::ast::compile_object(vm, source, &filename, mode, options, module)
        };
    }
    let source_text = Gc::<Str>::downcast(source);
    let source_data = Gc::<bytes::Bytes>::downcast(source);
    let raw = if let Some(text) = source_text.as_ref().and_then(ascii_text) {
        Cow::Borrowed(text.as_bytes())
    } else if let Some(data) = source_data.as_ref() {
        Cow::Borrowed(bytes::as_bytes(data))
    } else {
        Cow::Owned(source_bytes(&mut vm.rt, source, "compile")?)
    };
    let text = decode_source(vm, source, &raw, &filename, filename_object)?;
    // `PyCF_DONT_IMPLY_DEDENT` (0x200) and `PyCF_ALLOW_INCOMPLETE_INPUT` (0x4000), as codeop
    // and the interactive consoles use them; CPython's parser applies them to AST output too
    // (`codeop.compile_command(..., flags=PyCF_ONLY_AST)`).
    vm::source::check_incomplete_input(vm, &text, &filename, mode, flags as u32)?;
    if ast_output || source_options.type_comments {
        let ast = crate::stdlib::ast::from_text(vm, &text, &filename, &source_options, module)?;
        return if ast_output {
            Ok(ast)
        } else {
            crate::stdlib::ast::compile_object(vm, ast, &filename, mode, options, module)
        };
    }
    let unit = compile_unit(vm, &text, &filename, mode, options, module)?.map_err(|error| {
        let raised = syntax_error_text(&mut vm.rt, error, &text, &filename, mode);
        vm::source::set_syntax_metadata(vm, &text, mode);
        raised
    })?;
    let code = load_text_code(vm, unit, &text, mode, options)?;
    Ok(code.value(&vm.rt))
}

/// Loads the code `compile()`, `exec()` or `eval()` made from `text`, keeping the text for
/// CPython bytecode twins once a consumer asked for it (ADR 0181, `vm::code::keep_sources`).
fn load_text_code(
    vm: &mut VmThread,
    unit: compiler::CodeUnit,
    text: &str,
    mode: Mode,
    options: compiler::Options,
) -> PyResult<Gc<vm::code::Code>> {
    let code = vm::code::load_owned(vm, unit)?;
    if vm::code::keeps_sources(vm) {
        vm::code::retain(
            code,
            vm::code::Retained::Text {
                text: text.into(),
                mode,
                options,
            },
        );
    }
    Ok(code)
}
fn exec(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    execute(rt, args, names, Execution::Exec)
}
fn eval(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    execute(rt, args, names, Execution::Eval)
}
#[derive(Clone, Copy)]
enum Execution {
    Exec,
    Eval,
}
fn execute(rt: &mut Rt, args: &[Value], names: Value, execution: Execution) -> PyResult<Value> {
    let name = if matches!(execution, Execution::Eval) {
        "eval"
    } else {
        "exec"
    };
    let keyword_count = Gc::<tuple::Tuple>::downcast(names).map_or(0, tuple::len);
    let positional = args.len() - keyword_count;
    if positional == 0 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("{name}() takes at least 1 positional argument (0 given)"),
        ));
    }
    if matches!(execution, Execution::Exec) && positional > 3 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("exec() takes at most 3 positional arguments ({positional} given)"),
        ));
    }
    let (source, given_globals, given_locals, closure) = if matches!(execution, Execution::Exec) {
        let [a, b, c, d] = bind(
            rt,
            name,
            args,
            names,
            ["source", "globals", "locals", "closure"],
            1,
        )?;
        (a, b, c, d)
    } else {
        let [a, b, c] = bind(rt, name, args, names, ["source", "globals", "locals"], 1)?;
        (a, b, c, Value::UNBOUND)
    };
    let globals = if given_globals.is_none() || given_globals.is_unbound() {
        globals(rt, Value::NONE)?
    } else {
        given_globals
    };
    // 3.15: frozendict globals run read-only (ADR 0045). The code runs with the frozendict
    // itself as its globals (lookups read its table) and, by default, its locals mapping:
    // module-level stores, deletes and definitions reach it and fail as CPython's do, and
    // `global` stores and deletes raise in `STORE_GLOBAL`/`DELETE_GLOBAL`.
    let frozen = objects::dict::frozen_storage(globals);
    let global_dict = if let Some(table) = frozen {
        let key = rt.name(objects::Name::Builtins);
        if dict::lookup(rt, table, key)?.is_none() {
            return Err(rt.raise(
                Exc::TypeError,
                "cannot assign __builtins__ to frozendict globals",
            ));
        }
        table
    } else if let Some(global_dict) = Gc::<Dict>::downcast(globals) {
        global_dict
    } else {
        return Err(rt.raise(
            Exc::TypeError,
            if matches!(execution, Execution::Eval) {
                "globals must be a real dict; try eval(expr, {}, mapping)".to_owned()
            } else {
                format!(
                    "exec() globals must be a dict, not {}",
                    rt.type_name(globals)
                )
            },
        ));
    };
    let locals = if given_locals.is_none() || given_locals.is_unbound() {
        if given_globals.is_none() || given_globals.is_unbound() {
            locals(rt, Value::NONE)?
        } else {
            globals
        }
    } else {
        given_locals
    };
    if rt.type_of(locals).slot(Slot::GetItem).is_none() {
        return Err(rt.raise(
            Exc::TypeError,
            if matches!(execution, Execution::Eval) {
                "locals must be a mapping".to_owned()
            } else {
                format!(
                    "locals must be a mapping or None, not {}",
                    rt.type_name(locals)
                )
            },
        ));
    }
    let key = rt.name(objects::Name::Builtins);
    if dict::lookup(rt, global_dict, key)?.is_none() {
        // SAFETY: runtime belongs to VmThread.
        let vm = unsafe { VmThread::from_rt(rt) };
        let builtins = vm
            .python_frames()
            .next()
            .map_or_else(|| vm.builtins(), |frame| frame.function.builtins());
        dict::setitem(&mut vm.rt, global_dict, key, builtins)?;
    }
    let code = if let Some(code) = Gc::<Code>::downcast(source) {
        code
    } else {
        if !closure.is_unbound() && !closure.is_none() {
            return Err(rt.raise(
                Exc::TypeError,
                "closure can only be used when source is a code object",
            ));
        }
        let mut raw = source_bytes(rt, source, name)?;
        if matches!(execution, Execution::Eval) {
            let first = raw
                .iter()
                .position(|b| !matches!(b, b' ' | b'\t'))
                .unwrap_or(raw.len());
            raw.drain(..first);
        }
        let mode = if matches!(execution, Execution::Eval) {
            Mode::Expression
        } else {
            Mode::Module
        };
        let options = compiler_options(rt, 0, Inheritance::Caller, -1);
        // SAFETY: builtins run with their enclosing interpreter's runtime.
        let vm = unsafe { VmThread::from_rt(rt) };
        let text = decode_source(vm, source, &raw, "<string>", Value::NONE)?;
        let compiled = compile_unit(vm, &text, "<string>", mode, options, Value::NONE)?;
        let unit = compiled.map_err(|error| {
            let raised = syntax_error_text(&mut vm.rt, error, &text, "<string>", mode);
            vm::source::set_syntax_metadata(vm, &text, mode);
            raised
        })?;
        load_text_code(vm, unit, &text, mode, options)?
    };
    if matches!(execution, Execution::Eval) {
        let value = code.value(rt);
        // SAFETY: builtins run with their enclosing interpreter's runtime.
        crate::sys::audit(unsafe { VmThread::from_rt(rt) }, "exec", &[value])?;
    }
    let freevars = code.free_count();
    if freevars != 0
        && (matches!(execution, Execution::Eval) || closure.is_none() || closure.is_unbound())
    {
        return Err(rt.raise(
            Exc::TypeError,
            if matches!(execution, Execution::Eval) {
                "code object passed to eval() may not contain free variables".to_owned()
            } else {
                format!("code object requires a closure of exactly length {freevars}")
            },
        ));
    }
    if !closure.is_unbound() && !closure.is_none() {
        // Python code: exactly its cells. JavaScript code: room for every entry it reads
        // and a cell wherever it reads one (`Code::closure_len_fits`).
        let python = !code.has_flags(compiler::CodeFlags::JS);
        let valid = Gc::<tuple::Tuple>::exact(closure).is_some_and(|values| {
            let items = tuple::as_slice(&values);
            code.closure_len_fits(items.len())
                && if python {
                    items.iter().all(|&item| Gc::<vm::cell::ClosureCell>::downcast(item).is_some())
                } else {
                    code.closure_cell_mismatch(items).is_none()
                }
        });
        if freevars == 0 {
            return Err(rt.raise(Exc::TypeError, "cannot use a closure with this code object"));
        }
        if !valid {
            return Err(rt.raise(
                Exc::TypeError,
                format!("code object requires a closure of exactly length {freevars}"),
            ));
        }
    }
    // SAFETY: builtin runtime belongs to VmThread.
    let vm = unsafe { VmThread::from_rt(rt) };
    if matches!(execution, Execution::Exec) {
        let value = code.value(&vm.rt);
        crate::sys::audit(vm, "exec", &[value])?;
    }
    let builtins = dict::lookup(&mut vm.rt, global_dict, key)?.map_or_else(
        || vm.builtins(),
        |value| {
            Gc::<vm::module::Module>::downcast(value)
                .map_or(value, |module| vm::module::namespace(module).value(&vm.rt))
        },
    );
    // For frozendict globals the frozendict itself: `globals()` returns it.
    let function = function::new(vm, code, globals, builtins)?;
    if !closure.is_unbound() && !closure.is_none() {
        function::init_field(&vm.rt, function, FunctionField::Closure, closure);
    }
    let result = vmcall::run_with_locals(vm, function, locals)?;
    Ok(if matches!(execution, Execution::Exec) {
        if let Some(coroutine) = vm::generator::AnyGen::downcast(result)
            .filter(|object| object.kind() == vm::generator::GenKind::Coroutine)
        {
            vm::generator::finalize(vm, coroutine);
        }
        Value::NONE
    } else {
        result
    })
}
