//! Runtime source decoding and compilation, shared by imports, the CLI and dynamic code.
//!
//! Decoding owns PEP 263/BOM/newline policy; parsing never decodes its input again. Byte
//! compilation audits the original bytes, file compilation audits None, and decoding or
//! the already-decoded compilation core does not itself emit a compile event.
//! Direct CLI files use the stateless codec bridge; differences in a user codec's
//! incremental decoder (including a missing incremental decoder) are outside this bridge.
//! Source-loader inspection also uses Bytes policy, so malformed/custom-codec `get_source`
//! edges share compilation's exception wrapping and generated-NUL truncation.
//!
//! Module source files compile through the code cache ([`compile_module`]): x2's own
//! bytecode, serialised by `compiler::cache`, in standard `.pyc` files named as
//! `importlib.util.cache_from_source` names them (`__pycache__/<name>.x2-315.pyc`,
//! [`CACHE_TAG`], [`pyc_magic_number_token`]) beside the source, or in the per-user cache
//! directory (ADR 0033, 0079); importlib, `py_compile` and `compileall` share the files.
use std::borrow::Cow;
use std::cell::RefCell;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use abi::Value;
use compiler::cache::Blob;
use compiler::{CodeUnit, Options};
use frontend::ast::Mode;
use frontend::hash::FastMap;
use frontend::lex::{self, DecodeError, DecodeOptions, SourceKind};
use frontend::{CompileWarning, SyntaxError, SyntaxErrorKind, parse};
use objects::string::Str;
use objects::{
    Exc, Gc, PyResult, Raised, Rt, attribute, buffer, bytes, call, exceptions, int, intern, number,
    repr, string, tuple,
};

use crate::code::{self, Code};
use crate::{StateKey, VmThread, import};

/// Decodes source using the interpreter's codec registry and the entry point's policy.
pub fn decode(
    vm: &mut VmThread,
    raw: &[u8],
    filename: &str,
    kind: SourceKind<'_>,
) -> PyResult<String> {
    decode_borrowed(vm, raw, filename, kind).map(Cow::into_owned)
}

/// Decodes source without copying text that already needs no transformation.
pub fn decode_borrowed<'a>(
    vm: &mut VmThread,
    raw: &'a [u8],
    filename: &str,
    kind: SourceKind<'_>,
) -> PyResult<Cow<'a, str>> {
    let mut propagated = None;
    let mut generated_nul_prefix = None;
    let mut failed_encoding = None;
    let (decoded, nul_prefix) = {
        let mut decoder = |encoding: &str, data: &[u8]| {
            let Ok(text) = registry_decode(vm, encoding, data) else {
                if failed_encoding.is_none() {
                    failed_encoding = Some(encoding.to_owned());
                }
                return Err(decoder_error(vm, kind, filename, &mut propagated));
            };
            if matches!(kind, SourceKind::File { .. })
                && let Some(at) = text.find('\0')
            {
                generated_nul_prefix = lex::decode_with_options(
                    &text.as_bytes()[..at],
                    DecodeOptions {
                        decoder: None,
                        source: SourceKind::Unicode,
                    },
                )
                .ok()
                .map(|prefix| prefix.into_owned());
            }
            Ok(text)
        };
        let decoded = lex::decode_with_options(
            raw,
            DecodeOptions {
                decoder: Some(&mut decoder),
                source: kind,
            },
        );
        // File tokenization reports the decoded prefix preceding NUL, with zero columns.
        let nul_prefix = if matches!(kind, SourceKind::File { .. })
            && decoded.as_ref().is_err_and(|error| {
                error.message.as_ref() == "source code cannot contain null bytes"
            }) {
            raw.iter().position(|byte| *byte == 0).and_then(|at| {
                lex::decode_with_options(
                    &raw[..at],
                    DecodeOptions {
                        decoder: Some(&mut decoder),
                        source: kind,
                    },
                )
                .ok()
                .map(|text| text.into_owned())
            })
        } else {
            None
        };
        (decoded, nul_prefix)
    };
    if let Some(exception) = propagated {
        return Err(vm.rt.raise_value(exception));
    }
    match decoded {
        Ok(text) => Ok(text),
        Err(error) => Err(decoding_error(
            vm,
            error,
            raw,
            generated_nul_prefix.or(nul_prefix).as_deref(),
            failed_encoding.as_deref(),
            filename,
            kind,
        )),
    }
}

/// The compiler options for module code this interpreter loads: its `-O` level
/// ([`crate::program::flags`]), nothing inherited.
pub fn compile_options(vm: &VmThread) -> Options {
    Options {
        optimize: crate::program::flags(vm).optimize.min(2),
        ..Options::default()
    }
}

/// Compiles module bytes (the compile(bytes)/importlib path), including its compile audit.
pub fn compile(
    vm: &mut VmThread,
    raw: &[u8],
    filename: &str,
    options: &Options,
) -> PyResult<CodeUnit> {
    compile_bytes(vm, raw, filename, *options, Value::NONE)
}

/// [`compile`] with the module name compile-time warnings are attributed to (`None`: derived
/// from `filename` by `warnings`).
fn compile_bytes(
    vm: &mut VmThread,
    raw: &[u8],
    filename: &str,
    options: Options,
    module: Value,
) -> PyResult<CodeUnit> {
    if !raw.contains(&0) {
        let source = bytes::from_bytes(&mut vm.rt, raw)?;
        let filename_value = string::from_str(&mut vm.rt, filename)?;
        vm.audit("compile", &[source, filename_value])?;
    }
    let text = decode_borrowed(vm, raw, filename, SourceKind::Bytes)?;
    compile_text_in(vm, &text, filename, &options, Mode::Module, module)
}

/// Compiles a CLI script, auditing before decoding and using direct-file diagnostics.
pub fn compile_file(
    vm: &mut VmThread,
    raw: &[u8],
    filename: &str,
    options: &Options,
) -> PyResult<CodeUnit> {
    compile_file_with_text(vm, raw, filename, *options).map(|(unit, _)| unit)
}

/// Like [`compile_file`], returning the decoded text for a stdin program with no file
/// to read when a consumer later requests its CPython bytecode.
pub(crate) fn compile_file_with_text(
    vm: &mut VmThread,
    raw: &[u8],
    filename: &str,
    options: Options,
) -> PyResult<(CodeUnit, String)> {
    let filename_value = string::from_str(&mut vm.rt, filename)?;
    vm.audit("compile", &[Value::NONE, filename_value])?;
    let text = decode(vm, raw, filename, SourceKind::File { filename })?;
    let unit = compile_text(vm, &text, filename, &options)
        .inspect_err(|_| file_tokenizer_eof(&mut vm.rt, text.ends_with('\n')))?;
    Ok((unit, text))
}

/// CPython's file tokenizer reports a `\` that continues the last line into the end of the
/// file (`unexpected EOF while parsing`) with the line as the file holds it (no newline added
/// when the file has none), and, with no token on that line, at column -1: offset 0
/// (bpo-2180). `compile()` of the same text reports the column after the `\`.
fn file_tokenizer_eof(rt: &mut Rt, ends_with_newline: bool) {
    if !rt.pending_matches(Exc::SyntaxError) {
        return;
    }
    let exception = rt.take_exception();
    let text_of = |rt: &mut Rt, name: &'static str| -> Option<String> {
        let key = intern::intern_static(rt, name).ok()?;
        let value = attribute::getattr_opt(rt, exception, key).ok()??;
        Gc::<Str>::downcast(value).map(|text| text.to_string())
    };
    if text_of(rt, "msg").as_deref() == Some("unexpected EOF while parsing")
        && let Some(line) = text_of(rt, "text")
        && let Some(before) = line.trim_end_matches('\n').strip_suffix('\\')
    {
        if before.trim().is_empty()
            && let Ok(key) = intern::intern_static(rt, "offset")
        {
            let _ = attribute::setattr(rt, exception, key, Value::int(0).expect("zero"));
        }
        if !ends_with_newline
            && let Ok(key) = intern::intern_static(rt, "text")
            && let Ok(value) = string::from_str(rt, line.trim_end_matches('\n'))
        {
            let _ = attribute::setattr(rt, exception, key, value);
        }
    }
    rt.clear_exception();
    let _ = rt.raise_value(exception);
}

/// Compiles already-decoded, normalized module text; its caller owns compile auditing.
pub fn compile_text(
    vm: &mut VmThread,
    text: &str,
    filename: &str,
    options: &Options,
) -> PyResult<CodeUnit> {
    compile_text_mode(vm, text, filename, options, Mode::Module)
}

/// [`compile_text`] in parse mode `mode` (`Mode::Interactive` is `compile(..., 'single')`).
pub fn compile_text_mode(
    vm: &mut VmThread,
    text: &str,
    filename: &str,
    options: &Options,
    mode: Mode,
) -> PyResult<CodeUnit> {
    compile_text_in(vm, text, filename, options, mode, Value::NONE)
}

/// [`compile_text_mode`], issuing the compile-time warnings with `module` as their module.
///
/// `None` lets `warnings` derive the module from `filename`. Warnings are issued only here,
/// when x2 compiles, never when a code-cache entry is loaded (CPython: not for a `.pyc`).
pub fn compile_text_in(
    vm: &mut VmThread,
    text: &str,
    filename: &str,
    options: &Options,
    mode: Mode,
    module: Value,
) -> PyResult<CodeUnit> {
    let digits = vm.rt.shared().int_max_str_digits;
    let (result, warnings) = frontend::stack::with_budget(vm.rt.native_stack_budget(), || {
        frontend::with_int_max_str_digits(digits, || {
            compiler::compile_source(text, mode, filename, *options)
        })
    });
    let result = match (result, named_escape_check(vm)) {
        (Ok(_), Some(error)) => Err(error),
        (result, _) => result,
    };
    let failure = match warn_compile(vm, &warnings, filename, module, false)? {
        Some(error) => Err(error),
        None => result,
    };
    failure.map_err(|error| {
        let raised = syntax_error(vm, error, text, filename);
        set_syntax_metadata(vm, text, mode);
        raised
    })
}

/// Imports `unicodedata` after a parse that decoded a `\N` escape, as CPython's escape
/// decoder does at the first one (the module is then in `sys.modules`).
///
/// Returns the `SyntaxError` CPython raises at that literal when the import fails
/// (`sys.modules['unicodedata'] = None`); a parse without `\N` escapes imports nothing.
pub fn named_escape_check(vm: &mut VmThread) -> Option<SyntaxError> {
    let error = parse::take_named_escape()?;
    let imported = (|| -> PyResult<()> {
        let name = intern::intern_static(&mut vm.rt, "unicodedata")?;
        let level = Value::int(0).expect("level 0");
        import::import_name(vm, name, Value::NONE, Value::NONE, Value::NONE, level).map(drop)
    })();
    if imported.is_ok() {
        return None;
    }
    vm.rt.clear_exception();
    Some(error)
}

/// Statements the interactive loop has compiled past parsing (CPython's
/// `interp->_interactive_src_count`).
static INTERACTIVE_SOURCES: AtomicU64 = AtomicU64::new(0);

/// Compiles one statement of the interactive loop in `single` mode, as CPython's `run_mod`
/// does with interactive source.
///
/// A statement that parses becomes code named `<filename-N>` (`<stdin-0>`, `<stdin-1>`, …,
/// which tracebacks show as `filename`); its symbol-table and compiler errors carry that
/// name and take their line from `text`. Parser errors keep `filename`.
pub fn compile_interactive(
    vm: &mut VmThread,
    text: &str,
    filename: &str,
    options: &Options,
) -> PyResult<CodeUnit> {
    let generation = INTERACTIVE_SOURCES.load(Ordering::Relaxed);
    let interactive = format!(
        "{}-{generation}>",
        filename.strip_suffix('>').unwrap_or(filename)
    );
    let digits = vm.rt.shared().int_max_str_digits;
    let (result, warnings) = frontend::stack::with_budget(vm.rt.native_stack_budget(), || {
        frontend::with_int_max_str_digits(digits, || {
            compiler::compile_source(text, Mode::Interactive, &interactive, *options)
        })
    });
    let result = match (result, named_escape_check(vm)) {
        (Ok(_), Some(error)) => Err(error),
        (result, _) => result,
    };
    if !result.as_ref().is_err_and(|error| error.source_text) {
        INTERACTIVE_SOURCES.fetch_add(1, Ordering::Relaxed);
    }
    let failure = match warn_compile(vm, &warnings, filename, Value::NONE, false)? {
        Some(error) => Err(error),
        None => result,
    };
    failure.map_err(|mut error| {
        let name = if error.source_text {
            filename
        } else {
            error.source_text = true;
            interactive.as_str()
        };
        let raised = syntax_error(vm, error, text, name);
        set_syntax_metadata(vm, text, Mode::Interactive);
        raised
    })
}

/// Issues compile-time warnings in order, as CPython's `_PyErr_EmitSyntaxWarning` does.
///
/// Each goes through `_warnings.warn_explicit(message, category, filename, lineno[,
/// module])`.
///
/// The category is `SyntaxWarning`, or `DeprecationWarning` for invalid escape sequences
/// when `escapes_deprecated` (`ast.parse` with a `feature_version` below 3.12). When the
/// filters turn a warning into an error, that exception is cleared and the warning's
/// `SyntaxError` is returned for the caller to raise in its place.
///
/// # Errors
/// Any other exception the warning machinery raises.
pub fn warn_compile(
    vm: &mut VmThread,
    warnings: &[CompileWarning],
    filename: &str,
    module: Value,
    escapes_deprecated: bool,
) -> PyResult<Option<SyntaxError>> {
    if warnings.is_empty() {
        return Ok(None);
    }
    let name = intern::intern_static(&mut vm.rt, "_warnings")?;
    let zero = Value::int(0).expect("level 0");
    let native = import::import_name(vm, name, Value::NONE, Value::NONE, Value::NONE, zero)?;
    let key = intern::intern_static(&mut vm.rt, "warn_explicit")?;
    let warn = attribute::getattr(&mut vm.rt, native, key)?;
    for warning in warnings {
        let class = if warning.escape && escapes_deprecated {
            Exc::DeprecationWarning
        } else {
            Exc::SyntaxWarning
        };
        let category = vm.rt.ty(class.builtin()).value(&vm.rt);
        let message = string::from_str(&mut vm.rt, &warning.message)?;
        let file = string::from_str(&mut vm.rt, filename)?;
        let line = int::from_i64(&mut vm.rt, i64::from(warning.line))?;
        // `module=None` is the default: pass it only when there is a module name.
        let arguments = [message, category, file, line, module];
        let count = if module.is_none() { 4 } else { 5 };
        if let Err(raised) = call::call(&mut vm.rt, warn, &arguments[..count], Value::NONE) {
            if vm.rt.catch(class) {
                return Ok(Some(warning.error.clone()));
            }
            return Err(raised);
        }
    }
    Ok(None)
}

/// Sets CPython 3.13+'s `SyntaxError._metadata = (0, 0, source)` on the pending parse error.
///
/// The source is `text` parsed in `mode`, with a final newline added in `exec` mode;
/// `traceback.TracebackException` reads it to suggest keywords for typos (`imprt` →
/// `import`). Failures leave the pending error as it is.
pub fn set_syntax_metadata(vm: &mut VmThread, text: &str, mode: Mode) {
    let exception = vm.rt.exception_value();
    if exception.is_none() {
        return;
    }
    let source = if mode == Mode::Module && !text.ends_with('\n') {
        format!("{text}\n")
    } else {
        text.to_owned()
    };
    let pending = vm.rt.take_exception();
    let stored = (|| -> PyResult<()> {
        let zero = Value::int(0).expect("zero");
        let source = string::from_str(&mut vm.rt, &source)?;
        let metadata = tuple::from_slice(&mut vm.rt, &[zero, zero, source])?;
        let key = intern::intern_static(&mut vm.rt, "_metadata")?;
        attribute::setattr(&mut vm.rt, pending, key, metadata)
    })();
    if stored.is_err() {
        vm.rt.clear_exception();
    }
    let _ = vm.rt.raise_value(pending);
}

/// `PyCF_DONT_IMPLY_DEDENT`: an open block at the end of `single` input is not closed.
pub const PYCF_DONT_IMPLY_DEDENT: u32 = 0x200;
/// `PyCF_ALLOW_INCOMPLETE_INPUT`: input that needs more lines raises `_IncompleteInputError`.
pub const PYCF_ALLOW_INCOMPLETE_INPUT: u32 = 0x4000;

/// How a piece of interactive input parses (CPython's incomplete-input detection, probed on
/// 3.14.6 through `compile(source, name, mode, 0x4200)`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputState {
    /// The input parses.
    Parses,
    /// `single` input without a final newline ends inside an indented block, which
    /// `PyCF_DONT_IMPLY_DEDENT` does not close.
    OpenBlock,
    /// The parse fails only because the input ends: an open bracket, a backslash
    /// continuation, an unterminated triple-quoted string (or a string running to the end), or a
    /// grammar error at the end of the input (`if x:`, `try:` without `except`, `1 +`).
    NeedsMore,
    /// Any other syntax error.
    Invalid,
}

/// Classifies `text` parsed in `mode` (see [`InputState`]); `dont_imply_dedent` is
/// `PyCF_DONT_IMPLY_DEDENT`.
pub fn input_state(text: &str, mode: Mode, dont_imply_dedent: bool) -> InputState {
    classify(text, mode, dont_imply_dedent).0
}

/// [`input_state`], with the parse error and the warnings the parser issued before it.
fn classify(
    text: &str,
    mode: Mode,
    dont_imply_dedent: bool,
) -> (InputState, Option<SyntaxError>, Vec<CompileWarning>) {
    if mode == Mode::Interactive && dont_imply_dedent && !text.ends_with('\n') {
        let lexed = lex::tokenize_prefix(text);
        let end = u32::try_from(text.len()).unwrap_or(u32::MAX);
        if lexed.error.is_none()
            && lexed.tokens.iter().any(|token| {
                token.kind == frontend::token::TokenKind::Dedent && token.span.lo >= end
            })
        {
            return (InputState::OpenBlock, None, Vec::new());
        }
    }
    let (result, warnings) = parse::parse_with_warnings(text, mode);
    match result {
        Ok(_) => (InputState::Parses, None, warnings),
        Err(error) => {
            let state = if needs_more_input(&error, text, mode) {
                InputState::NeedsMore
            } else {
                InputState::Invalid
            };
            (state, Some(error), warnings)
        }
    }
}

/// Whether a single-quoted literal starting at `literal` runs to the end of the input:
/// only `\`-escaped newlines continue it. `padded` input ends with a newline CPython adds
/// (`exec` input), which ends the literal unless a backslash escapes it.
const fn reaches_end(literal: &[u8], padded: bool) -> bool {
    let mut index = 0;
    while index < literal.len() {
        match literal[index] {
            b'\\' => index += 2,
            b'\n' => return false,
            _ => index += 1,
        }
    }
    !padded || index > literal.len()
}

/// True when `error` (from parsing `text` in `mode`) is CPython's "end of source" case.
fn needs_more_input(error: &SyntaxError, text: &str, mode: Mode) -> bool {
    let message = error.message.as_ref();
    if matches!(
        message,
        "unclosed bracket"
            | "unexpected EOF in multi-line statement"
            | "unexpected EOF while parsing"
    ) {
        return true;
    }
    let at = (error.span.lo as usize).min(text.len());
    if message.starts_with("unterminated ") {
        let literal = text[at..].trim_start_matches(|ch: char| ch.is_ascii_alphabetic());
        if literal.starts_with("'''") || literal.starts_with("\"\"\"") {
            return true;
        }
        // CPython's f/t-string tokenizer reports a single-quoted literal cut by the end of
        // the input as an error, not as incomplete input.
        let padded = mode == Mode::Module && !text.ends_with('\n');
        return !message.starts_with("unterminated f-string")
            && !message.starts_with("unterminated t-string")
            && reaches_end(literal.as_bytes(), padded);
    }
    error.end_of_input.is_some()
}

/// Applies `compile()`'s `PyCF_DONT_IMPLY_DEDENT` and `PyCF_ALLOW_INCOMPLETE_INPUT` to
/// decoded `text` in `mode`.
///
/// Raises `_IncompleteInputError('incomplete input')` (with `PyCF_ALLOW_INCOMPLETE_INPUT`)
/// for input that needs more lines, and `SyntaxError: invalid syntax` at column 0 of the last
/// line for a `single` block left open by `PyCF_DONT_IMPLY_DEDENT` alone; otherwise the
/// caller compiles as usual (and reports any other error itself).
///
/// The `_IncompleteInputError` sits at the last line of `text`, its offset that line's length
/// in characters, `end_offset` -1 (CPython 3.14.6: `if 1:` → line 1, offset 5).
pub fn check_incomplete_input(
    vm: &mut VmThread,
    text: &str,
    filename: &str,
    mode: Mode,
    flags: u32,
) -> PyResult<()> {
    let dont_imply_dedent = flags & PYCF_DONT_IMPLY_DEDENT != 0;
    let allow_incomplete = flags & PYCF_ALLOW_INCOMPLETE_INPUT != 0;
    if !dont_imply_dedent && !allow_incomplete {
        return Ok(());
    }
    let digits = vm.rt.shared().int_max_str_digits;
    let (state, error, warnings) =
        frontend::stack::with_budget(vm.rt.native_stack_budget(), || {
            frontend::with_int_max_str_digits(digits, || classify(text, mode, dont_imply_dedent))
        });
    // `exec` input is tokenized with a final newline added: the location counts it.
    let padded = (mode == Mode::Module && !text.ends_with('\n')).then(|| format!("{text}\n"));
    let shown = padded.as_deref().unwrap_or(text);
    let (mut line_number, mut last_line) = shown
        .split_inclusive('\n')
        .enumerate()
        .last()
        .map_or((0, ""), |(index, line)| (index as i64 + 1, line));
    let incomplete = match state {
        InputState::Parses | InputState::Invalid => return Ok(()),
        InputState::NeedsMore if !allow_incomplete => return Ok(()),
        InputState::OpenBlock if !allow_incomplete => false,
        InputState::OpenBlock | InputState::NeedsMore => true,
    };
    // The parser issued its warnings before it met the end of the input.
    if let Some(failure) = warn_compile(vm, &warnings, filename, Value::NONE, false)? {
        return Err(syntax_error(vm, failure, text, filename));
    }
    let (class, message, offset, end_offset) = if incomplete {
        let mut offset = last_line.chars().count() as i64;
        let mut end_offset = -1;
        match &error {
            // A literal cut by the end of the input sits at its start; its text runs to the
            // end.
            Some(error) if error.message.starts_with("unterminated ") => {
                let start = line_start(shown, error.line);
                let lo = (error.span.lo as usize).clamp(start, shown.len());
                line_number = i64::from(error.line);
                last_line = &shown[start..];
                offset = shown[start..lo].chars().count() as i64 + 1;
            }
            // The first pass stopped at a token ending the last line (`x = 1 2` in `single`
            // mode): CPython reports its range.
            Some(SyntaxError {
                end_of_input: Some(token),
                ..
            }) if !token.is_empty() => {
                let start = shown.len() - last_line.len();
                let column = |at: u32| {
                    shown
                        .get(start..at as usize)
                        .map_or(0, |prefix| prefix.chars().count()) as i64
                        + 1
                };
                offset = column(token.lo);
                end_offset = column(token.hi);
            }
            _ => {}
        }
        (
            Exc::IncompleteInputError,
            "incomplete input",
            offset,
            end_offset,
        )
    } else {
        (Exc::SyntaxError, "invalid syntax", 0, 0)
    };
    let result: PyResult<Value> = (|| {
        let message = string::from_str(&mut vm.rt, message)?;
        let location = [
            string::from_str(&mut vm.rt, filename)?,
            int::from_i64(&mut vm.rt, line_number)?,
            int::from_i64(&mut vm.rt, offset)?,
            string::from_str(&mut vm.rt, last_line)?,
            int::from_i64(&mut vm.rt, line_number)?,
            int::from_i64(&mut vm.rt, end_offset)?,
        ];
        let location = tuple::from_slice(&mut vm.rt, &location)?;
        let arguments = tuple::from_slice(&mut vm.rt, &[message, location])?;
        let class = vm.rt.ty(class.builtin());
        exceptions::materialize(&mut vm.rt, class, objects::ErrArg::Args(arguments))
    })();
    Err(match result {
        Ok(exception) => vm.rt.raise_value(exception),
        Err(raised) => raised,
    })
}

/// A lexical error with CPython's message, given the decoded source `text`.
///
/// The lexer's
/// `unclosed bracket` is `'(' was never closed` (reported with `end_offset` 0), and a
/// character no token starts with is `invalid character '€' (U+20AC)` or, when not
/// printable, `invalid non-printable character U+0001`. Other errors are returned unchanged.
pub fn lexical_message(error: SyntaxError, text: &str) -> SyntaxError {
    let message = error.message.as_ref();
    let Some(character) = text
        .get(error.span.lo as usize..)
        .and_then(|tail| tail.chars().next())
    else {
        return error;
    };
    let point = u32::from(character);
    let mut tokenizer = error.tokenizer;
    let message = match message {
        "unclosed bracket" => format!("'{character}' was never closed"),
        "invalid syntax" | "invalid character in identifier"
            if character != '\n' && !unicode::isprintable(point) =>
        {
            tokenizer = true;
            format!("invalid non-printable character U+{point:04X}")
        }
        "invalid character in identifier" => {
            format!("invalid character '{character}' (U+{point:04X})")
        }
        _ => return error,
    };
    SyntaxError {
        message: message.into(),
        tokenizer,
        ..error
    }
}

/// Raises a parser/symtable/compiler `SyntaxError` using its already-decoded source text.
///
/// A bracket open at the end of the input is CPython's `'(' was never closed` (the
/// lexer's `unclosed bracket`).
pub fn syntax_error(vm: &mut VmThread, error: SyntaxError, text: &str, filename: &str) -> Raised {
    let error = lexical_message(error, text);
    if error.message.as_ref() == "source code string cannot contain null bytes" {
        return raise_syntax(&mut vm.rt, &error, None);
    }
    if error.line == 0 {
        return raise_syntax(
            &mut vm.rt,
            &error,
            Some(Location {
                filename,
                line: 0,
                offset: -1,
                text: None,
                end_line: None,
                end_offset: None,
            }),
        );
    }
    let start = line_start(text, error.line);
    let end = text
        .get(start..)
        .and_then(|tail| tail.find('\n').map(|end| start + end + 1))
        .unwrap_or(text.len());
    let line = text.get(start..end).unwrap_or("");
    let lo = (error.span.lo as usize).clamp(start, end);
    let hi = (error.span.hi as usize).clamp(lo, end);
    // CPython reports a stray character after `\` at that character, with no end.
    let after_backslash =
        error.message.as_ref() == "unexpected character after line continuation character";
    let offset = text
        .get(start..lo)
        .map_or(0, |prefix| prefix.chars().count()) as i64
        + 1
        + i64::from(after_backslash && lo + 1 < text.len());
    let mut end_offset = text
        .get(start..hi)
        .map_or(offset - 1, |prefix| prefix.chars().count() as i64)
        + 1;
    let tokenizer = error.tokenizer;
    let line = if !error.source_text {
        // Symbol-table and compiler errors read their line from the file, as CPython's
        // `PyErr_ProgramTextObject` does: a source without one has no text.
        program_text(filename, error.line)
    } else if tokenizer {
        Some(line.trim_end_matches('\n').to_owned())
    } else if line.ends_with('\n') {
        Some(line.to_owned())
    } else {
        Some(format!("{line}\n"))
    };
    if error.message.ends_with("was never closed") || after_backslash {
        end_offset = 0;
    } else if error.message.as_ref() == "unexpected EOF while parsing" {
        // The EOF token's column is -1.
        end_offset = -1;
    } else if tokenizer {
        if hi == lo {
            end_offset = offset;
        }
    } else if end_offset == offset {
        end_offset += 1;
    }
    // CPython's parser reports a decimal literal over the digit limit with no column.
    let offset = if error.is_digit_limit() {
        end_offset = 0;
        0
    } else {
        offset
    };
    raise_syntax(
        &mut vm.rt,
        &error,
        Some(Location {
            filename,
            line: i64::from(error.line),
            offset,
            text: line.as_deref(),
            end_line: Some(i64::from(error.line)),
            end_offset: Some(end_offset),
        }),
    )
}

/// Line `line` (1-based) of the file `filename`, newline included.
///
/// This is CPython's `PyErr_ProgramTextObject` for errors raised after parsing; `None` when
/// the file cannot be read (`<string>`, `<stdin>`) or is shorter.
pub fn program_text(filename: &str, line: u32) -> Option<String> {
    let raw = fs::read(filename).ok()?;
    let raw = raw.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&raw);
    let text = String::from_utf8_lossy(raw)
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let index = usize::try_from(line).ok()?.checked_sub(1)?;
    let found = text.split_inclusive('\n').nth(index)?;
    Some(format!("{}\n", found.trim_end_matches('\n')))
}

#[derive(Clone, Copy)]
struct Location<'a> {
    filename: &'a str,
    line: i64,
    offset: i64,
    text: Option<&'a str>,
    end_line: Option<i64>,
    end_offset: Option<i64>,
}

fn raise_syntax(rt: &mut Rt, error: &SyntaxError, location: Option<Location<'_>>) -> Raised {
    if !error.kind.is_syntax() {
        return raise_unlocated(rt, error);
    }
    let result: PyResult<Value> = (|| {
        let message = string::from_str(rt, &error.message)?;
        syntax_value(rt, error.kind, message, location)
    })();
    match result {
        Ok(exception) => rt.raise_value(exception),
        Err(raised) => raised,
    }
}

fn syntax_value(
    rt: &mut Rt,
    kind: SyntaxErrorKind,
    message: Value,
    location: Option<Location<'_>>,
) -> PyResult<Value> {
    let argument = if let Some(location) = location.filter(|_| kind.is_syntax()) {
        // CPython's decoding errors carry `(filename, lineno, offset, text)` only.
        let width = if location.end_line.is_none() && location.end_offset.is_none() {
            4
        } else {
            6
        };
        let mut fields = [Value::NONE; 6];
        fields[0] = string::from_str(rt, location.filename)?;
        fields[1] = int::from_i64(rt, location.line)?;
        fields[2] = int::from_i64(rt, location.offset)?;
        if let Some(text) = location.text {
            fields[3] = string::from_str(rt, text)?;
        }
        if let Some(line) = location.end_line {
            fields[4] = int::from_i64(rt, line)?;
        }
        if let Some(offset) = location.end_offset {
            fields[5] = int::from_i64(rt, offset)?;
        }
        let location = tuple::from_slice(rt, &fields[..width])?;
        objects::ErrArg::Args(tuple::from_slice(rt, &[message, location])?)
    } else {
        objects::ErrArg::Value(message)
    };
    let class = rt.ty(compile_error_class(kind).builtin());
    exceptions::materialize(rt, class, argument)
}

/// Raises a compile error whose class is not `SyntaxError` (`MemoryError`,
/// `RecursionError`): an instance carrying only the message.
///
/// It is constructed eagerly,
/// since a lazily raised `MemoryError` becomes the message-less emergency instance.
pub fn raise_unlocated(rt: &mut Rt, error: &SyntaxError) -> Raised {
    let result = (|| {
        let class = rt.ty(compile_error_class(error.kind).builtin()).value(rt);
        let message = string::from_str(rt, &error.message)?;
        call::call(rt, class, &[message], Value::NONE)
    })();
    match result {
        Ok(exception) => rt.raise_value(exception),
        Err(raised) => raised,
    }
}

/// The exception class raised for a compile error of class `kind`.
pub const fn compile_error_class(kind: SyntaxErrorKind) -> Exc {
    match kind {
        SyntaxErrorKind::Syntax => Exc::SyntaxError,
        SyntaxErrorKind::Indentation => Exc::IndentationError,
        SyntaxErrorKind::Tab => Exc::TabError,
        SyntaxErrorKind::Memory => Exc::MemoryError,
        SyntaxErrorKind::Recursion => Exc::RecursionError,
    }
}

fn line_start(text: &str, line: u32) -> usize {
    text.split_inclusive('\n')
        .take(line.saturating_sub(1) as usize)
        .map(str::len)
        .sum::<usize>()
        .min(text.len())
}

fn decoding_error(
    vm: &mut VmThread,
    error: SyntaxError,
    raw: &[u8],
    nul_prefix: Option<&str>,
    encoding: Option<&str>,
    filename: &str,
    kind: SourceKind<'_>,
) -> Raised {
    if error.line == 0 {
        if error.message.as_ref() == "source code string cannot contain null bytes" {
            return raise_syntax(&mut vm.rt, &error, None);
        }
        return raise_syntax(
            &mut vm.rt,
            &error,
            Some(Location {
                filename,
                line: 0,
                offset: -1,
                text: None,
                end_line: None,
                end_offset: None,
            }),
        );
    }
    if error.message.as_ref() == "source code cannot contain null bytes" {
        let prefix = nul_prefix.unwrap_or("");
        let line = prefix.rsplit('\n').next().unwrap_or("");
        return raise_syntax(
            &mut vm.rt,
            &error,
            Some(Location {
                filename,
                line: i64::from(error.line),
                offset: 0,
                text: Some(line),
                end_line: Some(i64::from(error.line)),
                end_offset: Some(0),
            }),
        );
    }
    let raw = raw.strip_prefix(b"\xef\xbb\xbf").unwrap_or(raw);
    let mut normalized = Vec::with_capacity(raw.len());
    let mut at = 0;
    while at < raw.len() {
        if raw[at] == b'\r' {
            normalized.push(b'\n');
            at += 1;
            if raw.get(at) == Some(&b'\n') {
                at += 1;
            }
        } else {
            normalized.push(raw[at]);
            at += 1;
        }
    }
    let text = String::from_utf8_lossy(&normalized);
    let start = line_start(&text, error.line);
    let inclusive = text
        .get(start..)
        .unwrap_or("")
        .split_inclusive('\n')
        .next()
        .unwrap_or("");
    let line = inclusive.trim_end_matches('\n');
    let bom_mismatch =
        error.message.starts_with("encoding problem:") && error.message.ends_with(" with BOM");
    if matches!(kind, SourceKind::File { .. }) && error.message.starts_with("(unicode error)") {
        let mut decoded_line = None;
        if let Some(encoding) = encoding {
            let prefix_len = normalized
                .split_inclusive(|byte| *byte == b'\n')
                .take(error.line as usize)
                .map(<[u8]>::len)
                .sum::<usize>();
            match registry_decode(vm, encoding, &normalized[..prefix_len]) {
                Ok(prefix) => {
                    if let Ok(prefix) = lex::decode_with_options(
                        prefix.as_bytes(),
                        DecodeOptions {
                            decoder: None,
                            source: SourceKind::Unicode,
                        },
                    ) {
                        decoded_line = prefix
                            .split_inclusive('\n')
                            .nth(error.line.saturating_sub(1) as usize)
                            .map(str::to_owned);
                    }
                }
                Err(_) => vm.rt.clear_exception(),
            }
        }
        return raise_syntax(
            &mut vm.rt,
            &error,
            Some(Location {
                filename,
                line: i64::from(error.line),
                offset: 0,
                text: Some(decoded_line.as_deref().unwrap_or(inclusive)),
                end_line: Some(i64::from(error.line)),
                end_offset: Some(-1),
            }),
        );
    }
    let offset = if bom_mismatch {
        0
    } else {
        let raw_line = normalized
            .split(|byte| *byte == b'\n')
            .nth(error.line.saturating_sub(1) as usize)
            .unwrap_or(&[]);
        let bad = std::str::from_utf8(raw_line)
            .err()
            .map_or(0, |error| error.valid_up_to());
        String::from_utf8_lossy(&raw_line[..bad]).chars().count() as i64 + 1
    };
    let end_offset = if bom_mismatch {
        line.chars().count() as i64
            + i64::from(!matches!(kind, SourceKind::Bytes) || error.line != 1)
    } else {
        offset
    };
    raise_syntax(
        &mut vm.rt,
        &error,
        Some(Location {
            filename,
            line: i64::from(error.line),
            offset,
            text: Some(line),
            end_line: Some(i64::from(error.line)),
            end_offset: Some(end_offset),
        }),
    )
}

fn registry_decode(vm: &mut VmThread, encoding: &str, data: &[u8]) -> PyResult<String> {
    let name = string::from_str(&mut vm.rt, encoding)?;
    let info = vm.rt.lookup_codec(name)?;
    let result: PyResult<String> = (|| {
        let text_flag = intern::intern_static(&mut vm.rt, "_is_text_encoding")?;
        if let Some(flag) = attribute::getattr_opt(&mut vm.rt, info, text_flag)?
            && !number::truthy(&mut vm.rt, flag)?
        {
            return Err(vm.rt.raise(
                Exc::LookupError,
                format_args!("'{encoding}' is not a text encoding{NON_TEXT_HINT}"),
            ));
        }
        let Some(info) = Gc::<tuple::Tuple>::downcast(info).filter(|info| tuple::len(*info) == 4)
        else {
            return Err(vm.rt.raise(
                Exc::TypeError,
                "codec search functions must return 4-tuples",
            ));
        };
        let decoder = tuple::item(info, 1);
        let data = bytes::from_bytes(&mut vm.rt, data)?;
        let view = buffer::anonymous_memoryview(&mut vm.rt, data)?;
        // PyUnicode_Decode uses one argument: strict is the decoder's default, not an
        // explicitly supplied second argument. The memoryview's Python-visible obj is None.
        let decoded = call::call(&mut vm.rt, decoder, &[view], Value::NONE)?;
        let Some(result) =
            Gc::<tuple::Tuple>::downcast(decoded).filter(|result| tuple::len(*result) == 2)
        else {
            return Err(vm.rt.raise(
                Exc::TypeError,
                "decoder must return a tuple (object,integer)",
            ));
        };
        let text = tuple::item(result, 0);
        if Gc::<Str>::downcast(text).is_none() {
            return Err(vm.rt.raise(Exc::TypeError, format_args!("'{encoding}' decoder returned '{}' instead of 'str'; use codecs.decode() to decode to arbitrary types", vm.rt.type_name(text))));
        }
        // The consumed-count item is deliberately ignored, including its type, as CPython does.
        unicode_text(&mut vm.rt, text)
    })();
    result
}

fn unicode_text(rt: &mut Rt, mut value: Value) -> PyResult<String> {
    let utf8 = intern::intern_static(rt, "utf-8")?;
    loop {
        let text = Gc::<Str>::downcast(value).expect("decoder output checked as str");
        let encoded = string::encode(rt, text, utf8, Value::MISSING)?;
        match String::from_utf8(encoded) {
            Ok(text) => return Ok(text),
            // A registered strict handler can supply arbitrary replacement bytes. Decode
            // those through the same strict route rather than constructing an invalid str.
            Err(error) => value = bytes::decode(rt, error.as_bytes(), utf8, Value::MISSING)?,
        }
    }
}

/// The advice `registry_decode` appends to its non-text codec error, which a script file's
/// tokenizer (CPython's `fp_setreadl`) does not give.
const NON_TEXT_HINT: &str = "; use codecs.decode() to handle arbitrary codecs";

fn decoder_error(
    vm: &mut VmThread,
    kind: SourceKind<'_>,
    filename: &str,
    propagated: &mut Option<Value>,
) -> DecodeError {
    let file = matches!(kind, SourceKind::File { .. });
    let invalid = vm.rt.pending_matches(Exc::UnicodeDecodeError);
    let wrapped =
        file || vm.rt.pending_matches(Exc::ValueError) || vm.rt.pending_matches(Exc::LookupError);
    let lookup = vm.rt.pending_matches(Exc::LookupError);
    let exception = vm.rt.take_exception();
    if !wrapped {
        *propagated = Some(exception);
        return DecodeError::Other { message: "".into() };
    }
    if file && !invalid {
        if !lookup {
            return DecodeError::Other { message: "".into() };
        }
        // A script file names an unknown codec `unknown encoding: X`, a non-text one
        // `'X' is not a text encoding`.
        let message = repr::to_str(&mut vm.rt, exception)
            .and_then(|message| unicode_text(&mut vm.rt, message));
        return if let Ok(message) = message {
            match message.strip_suffix(NON_TEXT_HINT) {
                Some(message) => DecodeError::Other {
                    message: message.into(),
                },
                None => DecodeError::UnknownEncoding,
            }
        } else {
            vm.rt.clear_exception();
            DecodeError::UnknownEncoding
        };
    }
    if !file {
        let wrapped = repr::to_str(&mut vm.rt, exception).and_then(|message| {
            syntax_value(
                &mut vm.rt,
                SyntaxErrorKind::Syntax,
                message,
                Some(Location {
                    filename,
                    line: 0,
                    offset: -1,
                    text: None,
                    end_line: None,
                    end_offset: None,
                }),
            )
        });
        *propagated = Some(match wrapped {
            Ok(value) => value,
            Err(_) => vm.rt.take_exception(),
        });
        return DecodeError::Other { message: "".into() };
    }
    let detail: PyResult<_> = (|| {
        let message = repr::to_str(&mut vm.rt, exception)?;
        let message = unicode_text(&mut vm.rt, message)?;
        let start_key = intern::intern_static(&mut vm.rt, "start")?;
        let end_key = intern::intern_static(&mut vm.rt, "end")?;
        let start = attribute::getattr(&mut vm.rt, exception, start_key)?;
        let end = attribute::getattr(&mut vm.rt, exception, end_key)?;
        let start = number::index_isize(&mut vm.rt, start, Some(Exc::OverflowError))?;
        let end = number::index_isize(&mut vm.rt, end, Some(Exc::OverflowError))?;
        Ok(DecodeError::Invalid {
            message: message.into_boxed_str(),
            start: start.max(0) as usize,
            end: end.max(0) as usize,
        })
    })();
    if let Ok(detail) = detail {
        detail
    } else {
        if file {
            vm.rt.clear_exception();
        } else {
            *propagated = Some(vm.rt.take_exception());
        }
        DecodeError::Other { message: "".into() }
    }
}

/// Code-cache counters of one interpreter ([`code_cache_stats`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CodeCacheStats {
    /// Modules whose code came from the cache.
    pub hits: u64,
    /// Modules compiled from source because no valid entry existed.
    pub misses: u64,
    /// Entries written.
    pub writes: u64,
}

static CACHE_HITS: StateKey = StateKey::new("source.code_cache_hits");
static CACHE_MISSES: StateKey = StateKey::new("source.code_cache_misses");
static CACHE_WRITES: StateKey = StateKey::new("source.code_cache_writes");

/// The interpreter's code-cache counters.
pub fn code_cache_stats(vm: &VmThread) -> CodeCacheStats {
    let read = |key: &'static StateKey| {
        let value = vm.state(key);
        if value.is_int() {
            value.as_int() as u64
        } else {
            0
        }
    };
    CodeCacheStats {
        hits: read(&CACHE_HITS),
        misses: read(&CACHE_MISSES),
        writes: read(&CACHE_WRITES),
    }
}

/// Adds one to a code-cache counter.
fn bump(vm: &mut VmThread, key: &'static StateKey) {
    let value = vm.state(key);
    let next = if value.is_int() {
        value.as_int() + 1
    } else {
        1
    };
    vm.set_state(key, Value::int(next).unwrap_or(value));
}

/// Compiles the module source file `path` (its code named `filename`, its compile-time
/// warnings attributed to the module `module`) with `options`, through the code cache.
///
/// An entry is used when its key matches: the bytecode format ([`compiler::cache::magic`]),
/// the source's canonical path, size and modification time (ns), `filename` and the options that
/// change the output; the blob must then match its checksum and decode (entries are verified
/// before they are written). Otherwise the source is read and
/// compiled, and the entry is written (atomically: a temporary file renamed into place)
/// unless `sys.dont_write_bytecode` is true or `sys` is absent; a standard-library module's
/// entry in the user cache is written regardless, as CPython's `-B` never keeps it from the
/// `.pyc` files its installer compiled for the standard library. Stale, foreign or corrupt
/// entries are ignored and overwritten. Entries live, in lookup order:
/// `sys.pycache_prefix/<source dir>/<stem>.x2-315.pyc` when the prefix is set (only there);
/// else `<source dir>/__pycache__/<stem>.x2-315.pyc` (not for the standard library), then
/// `<user cache>/x2/code/<format>/<hash of the canonical path>-<stem>.x2-315.pyc` with the
/// user cache `$XDG_CACHE_HOME`, `~/Library/Caches` (macOS) or `~/.cache` and `<format>` the
/// bytecode format magic in hex, so builds of different formats keep separate entries instead
/// of overwriting each other's. `X2_CODE_CACHE=0` disables the cache.
///
/// # Errors
/// `OSError` when the source cannot be read; the compile errors of [`compile`].
pub fn compile_module(
    vm: &mut VmThread,
    path: &Path,
    filename: &str,
    module: Option<&str>,
    options: &Options,
) -> PyResult<Gc<Code>> {
    compile_cached(vm, path, filename, *options, None, None, |vm, raw| {
        // Compile-time warnings name the module, as `source_to_code(…, module=fullname)` does.
        let module = match module {
            Some(name) => string::from_str(&mut vm.rt, name)?,
            None => Value::NONE,
        };
        compile_bytes(vm, &raw, filename, *options, module)
    })
}

/// Caches a JS or TS unit separately from Python, invalidating it when TS lowering changes
/// or `variant` (what else shapes the output, such as the JSX options) differs.
///
/// `source` is the file's contents when the caller already read them (a main script);
/// otherwise the file is read only on a cache miss. `compile` turns the contents into a unit.
pub(crate) fn compile_ts_module(
    vm: &mut VmThread,
    path: &Path,
    filename: &str,
    variant: &[u8],
    source: Option<Vec<u8>>,
    compile: impl FnOnce(&mut VmThread, Vec<u8>) -> PyResult<CodeUnit>,
) -> PyResult<Gc<Code>> {
    const CODEGEN: [u8; 8] = *include_bytes!(concat!(env!("OUT_DIR"), "/ts-codegen.hash"));
    let mut fingerprint = Vec::with_capacity(CODEGEN.len() + 4 + variant.len());
    fingerprint.extend_from_slice(&CODEGEN);
    fingerprint.extend_from_slice(&u32::try_from(variant.len()).unwrap_or(u32::MAX).to_le_bytes());
    fingerprint.extend_from_slice(variant);
    compile_cached(vm, path, filename, Options::default(), Some(&fingerprint), source, compile)
}

/// The source of a [`compile_cached`] module: open (read only on a miss), already read, or
/// unopenable (an entry may still match its `stat`, as importlib's `get_code` allows).
enum SourceFile {
    Open(File),
    Read(Vec<u8>),
    Failed(std::io::Error),
}

/// The code of the module source file at `path` through the code cache ([`compile_module`]).
///
/// The source is opened once: its `fstat` keys the entry and a miss reads it from the same
/// descriptor. A miss whose unit is not written loads the unit directly
/// ([`code::load_owned`]) instead of encoding a blob only to decode it again; a written unit
/// is verified (the only verification a fresh unit gets in release builds), encoded once
/// and loaded from that blob, as a hit is.
fn compile_cached(
    vm: &mut VmThread,
    path: &Path,
    filename: &str,
    options: Options,
    ts_codegen: Option<&[u8]>,
    source: Option<Vec<u8>>,
    compile: impl FnOnce(&mut VmThread, Vec<u8>) -> PyResult<CodeUnit>,
) -> PyResult<Gc<Code>> {
    let source = match source {
        Some(raw) => SourceFile::Read(raw),
        None => File::open(path).map_or_else(SourceFile::Failed, SourceFile::Open),
    };
    let metadata = match &source {
        SourceFile::Open(file) => file.metadata().ok(),
        SourceFile::Read(_) | SourceFile::Failed(_) if *CACHE_ENABLED => fs::metadata(path).ok(),
        SourceFile::Read(_) | SourceFile::Failed(_) => None,
    };
    let entry = if *CACHE_ENABLED {
        metadata
            .as_ref()
            .and_then(|metadata| CacheEntry::new(vm, path, metadata, filename, options, ts_codegen))
    } else {
        None
    };
    let verbose = crate::program::flags(vm).verbose > 0;
    if let Some(entry) = &entry {
        if let Some((blob, location, trusted)) = entry.read() {
            bump(vm, &CACHE_HITS);
            if verbose {
                eprintln!("# {} matches {}", location.display(), path.display());
                eprintln!("# code object from '{}'", location.display());
            }
            // An importlib-written file was verified: rewrite it with x2's trailer so the
            // next start-up decodes it without verifying.
            if !trusted && entry.may_write(vm) && entry.write(&blob).is_some() {
                bump(vm, &CACHE_WRITES);
            }
            return vm.load_blob(blob);
        }
        bump(vm, &CACHE_MISSES);
    }
    let raw = match source {
        SourceFile::Read(raw) => raw,
        SourceFile::Open(file) => read_open(&file, metadata.as_ref().map(fs::Metadata::len))
            .map_err(|error| import::os_error(&mut vm.rt, error, path))?,
        SourceFile::Failed(error) => return Err(import::os_error(&mut vm.rt, error, path)),
    };
    let unit = compile(vm, raw)?;
    if verbose {
        eprintln!("# code object from {}", path.display());
    }
    // Only units that pass the verifier are written: a cached entry is loaded without it.
    let Some(entry) = entry.filter(|entry| entry.may_write(vm) && compiler::verify(&unit).is_ok())
    else {
        return code::load_owned(vm, unit);
    };
    let blob = Blob::new(compiler::cache::encode(&unit))
        .map_err(|error| vm.rt.raise(Exc::SystemError, format_args!("{error}")))?;
    if let Some(location) = entry.write(&blob) {
        bump(vm, &CACHE_WRITES);
        if verbose {
            eprintln!("# created '{}'", location.display());
        }
    }
    vm.load_blob(blob)
}

/// The contents of the open source `file`, `size` bytes by its `fstat` when known: no second
/// `fstat` and seek as `fs::read` makes.
fn read_open(file: &File, size: Option<u64>) -> std::io::Result<Vec<u8>> {
    let mut raw = Vec::new();
    if let Some(size) = size.and_then(|size| usize::try_from(size).ok()) {
        // One byte more than the size, so reading to the end needs no regrowth.
        raw.reserve_exact(size.saturating_add(1));
    }
    // `take` hides `File`'s own `read_to_end`, which would `fstat` and seek again for its size
    // hint.
    file.take(u64::MAX).read_to_end(&mut raw)?;
    Ok(raw)
}

/// `X2_CODE_CACHE` is not `0`.
static CACHE_ENABLED: LazyLock<bool> =
    LazyLock::new(|| std::env::var_os("X2_CODE_CACHE").is_none_or(|value| value != "0"));

/// The canonical standard-library directory (never written to).
static STDLIB: LazyLock<Option<PathBuf>> =
    LazyLock::new(|| import::default_stdlib_path().canonicalize().ok());

/// `<user cache>/x2/code/<format>`: this bytecode format's entries ([`compile_module`]).
static USER_CACHE: LazyLock<Option<PathBuf>> = LazyLock::new(|| {
    let root = user_cache_root()?;
    Some(root.join(format!("{:016x}", compiler::cache::magic())))
});

/// `<user cache>/x2/code`.
pub(crate) fn user_cache_root() -> Option<PathBuf> {
    let non_empty = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
    if let Some(base) = non_empty("XDG_CACHE_HOME").map(PathBuf::from)
        && base.is_absolute()
    {
        return Some(base.join("x2").join("code"));
    }
    let home = PathBuf::from(non_empty("HOME")?);
    let base = if cfg!(target_os = "macos") {
        home.join("Library").join("Caches")
    } else {
        home.join(".cache")
    };
    Some(base.join("x2").join("code"))
}

/// How long a bytecode format's directory in the user cache, or a file of the former flat
/// layout, may go unwritten before a build of another format removes it.
const USER_CACHE_STALE: Duration = Duration::from_hours(30 * 24);

/// Removes from `<user cache>/x2/code` what no build wrote for [`USER_CACHE_STALE`]: the
/// directories of other bytecode formats (every compiler change makes one) and files of the
/// former flat layout. Runs when this format's directory is first created; a directory still in
/// use only loses entries that are rewritten on their next import.
fn prune_user_cache(current: &Path) {
    let Some(root) = current.parent() else {
        return;
    };
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path == current {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        let stale = metadata
            .modified()
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age >= USER_CACHE_STALE);
        if stale {
            let _ = if metadata.is_dir() {
                fs::remove_dir_all(&path)
            } else {
                fs::remove_file(&path)
            };
        }
    }
}

/// `sys.implementation.cache_tag`: importlib and this cache name their bytecode files
/// `__pycache__/<stem>.<tag>.pyc` (ADR 0033, 0079).
pub const CACHE_TAG: &str = "x2-315";

/// `_imp.pyc_magic_number_token`, the first four bytes of every `.pyc` file x2's importlib,
/// `py_compile` and `compileall` write and the only ones they accept (ADR 0079).
///
/// Two little-endian bytes then `\r\n`, as CPython's. The two bytes are `0x8000..0xC000`
/// (CPython 3 uses `3000..4000`, CPython 2 values from 50428 up), derived from
/// `compiler::cache::magic`, so a build with another code format or opcode table rejects
/// older files as stale instead of failing to unmarshal them.
pub fn pyc_magic_number_token() -> u32 {
    let magic = compiler::cache::magic();
    let folded = (magic ^ (magic >> 16) ^ (magic >> 32) ^ (magic >> 48)) & 0x3fff;
    0x0a0d_8000 | u32::try_from(folded).expect("fourteen bits")
}

/// One module's cache key and candidate files.
///
/// A file is a standard `.pyc` file importlib, `py_compile` and `compileall` read and write
/// (ADR 0033, 0079): x2's magic number, flags `0`, the source's 32-bit modification time and
/// size, then the module's code as `marshal` writes it (`b'C'`, kind `0`, the `i32` length and
/// the `compiler::cache` blob). x2's writer appends a trailer `marshal.loads` ignores: the
/// native key and the blob's checksum.
struct CacheEntry {
    /// The native key a trailer must equal (before the blob's checksum).
    key: Vec<u8>,
    /// The source's modification time in whole seconds, truncated to 32 bits (the `.pyc`
    /// header's field).
    source_mtime: u32,
    /// The source's size, truncated to 32 bits.
    source_size: u32,
    /// For Python only, the file name an importlib-written unit must carry.
    importlib_filename: Option<Box<str>>,
    /// Where an entry may live, in lookup and write order.
    locations: Vec<PathBuf>,
    /// A standard-library module's entry in the user cache: written whatever
    /// `sys.dont_write_bytecode` says ([`compile_module`]).
    always_written: bool,
}

/// `marshal`'s `FLAG_REF` bit on a type code.
const MARSHAL_FLAG_REF: u8 = 0x80;

/// Classifies the outer marshalled x2 code-object marker.
pub(crate) fn marshalled_code_kind(body: &[u8]) -> Option<u8> {
    let (&[tag, kind], _) = body.split_first_chunk::<2>()?;
    (tag & !MARSHAL_FLAG_REF == b'C').then_some(kind)
}

/// Splits a marshalled compiled unit into its blob and any trailing data.
pub(crate) fn marshalled_unit(body: &[u8]) -> Option<(&[u8], &[u8])> {
    let length = marshalled_unit_len(body)?;
    body.get(6..)?.split_at_checked(length)
}

/// The blob length a marshalled compiled unit's marker (`b'C'`, kind `0`, the `i32` length)
/// declares; `body` may stop after the marker.
fn marshalled_unit_len(body: &[u8]) -> Option<usize> {
    if marshalled_code_kind(body) != Some(0) {
        return None;
    }
    let (length, _) = body.get(2..)?.split_first_chunk::<4>()?;
    usize::try_from(i32::from_le_bytes(*length)).ok()
}

thread_local! {
    /// Each source directory's canonical path ([`canonical_source_path`]), by its absolute
    /// path as given.
    static CANONICAL_DIRECTORIES: RefCell<FastMap<PathBuf, PathBuf>> =
        RefCell::new(FastMap::default());
}

/// The canonical path of the source file `path` for a cache key: its directory canonicalized
/// once per thread, then its own name.
///
/// `fs::canonicalize` resolves every component on each call (one `getattrlist` or `lstat`
/// per component, the largest cost of a cached import). The file's own name is not resolved:
/// a symbolic link to a source names its entry by the link, which only means another key and
/// user-cache file than the target's; the key's size and modification time come from the
/// opened file either way. A directory link retargeted while the process runs keeps its
/// first resolution, which again only names entries.
fn canonical_source_path(path: &Path) -> Option<PathBuf> {
    let (Some(directory), Some(name)) = (path.parent(), path.file_name()) else {
        return fs::canonicalize(path).ok();
    };
    let directory = if directory.is_absolute() {
        Cow::Borrowed(directory)
    } else {
        Cow::Owned(std::env::current_dir().ok()?.join(directory))
    };
    CANONICAL_DIRECTORIES.with_borrow_mut(|directories| {
        if let Some(canonical) = directories.get(&*directory) {
            return Some(canonical.join(name));
        }
        let canonical = fs::canonicalize(&*directory).ok()?;
        let path = canonical.join(name);
        directories.insert(directory.into_owned(), canonical);
        Some(path)
    })
}

impl CacheEntry {
    /// The entry for the source `path` whose `fstat` (or `stat`) is `metadata`.
    fn new(
        vm: &mut VmThread,
        path: &Path,
        metadata: &fs::Metadata,
        filename: &str,
        options: Options,
        ts_codegen: Option<&[u8]>,
    ) -> Option<Self> {
        let canonical = canonical_source_path(path)?;
        let modified = metadata.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
        let options_bits = u32::from(options.optimize)
            | (u32::from(options.future_annotations) << 8)
            | (u32::from(options.top_level_await) << 9);
        let mut key = b"X2KY".to_vec();
        // The bytecode format, not the build: every x2 build with the same format shares
        // entries (ADR 0033).
        key.extend_from_slice(&compiler::cache::magic().to_le_bytes());
        key.extend_from_slice(&metadata.len().to_le_bytes());
        key.extend_from_slice(&modified.as_nanos().to_le_bytes());
        key.extend_from_slice(&options_bits.to_le_bytes());
        if let Some(fingerprint) = ts_codegen {
            key.extend_from_slice(fingerprint);
        }
        for text in [canonical.as_os_str().as_encoded_bytes(), filename.as_bytes()] {
            key.extend_from_slice(&u32::try_from(text.len()).ok()?.to_le_bytes());
            key.extend_from_slice(text);
        }
        // `importlib.util.cache_from_source(path)`: the source's own stem, the tag, `.opt-N`
        // under `-O`, `.pyc`.
        let name = if ts_codegen.is_some() {
            format!("{}.{CACHE_TAG}.pyc", path.file_name()?.to_string_lossy())
        } else if options.optimize == 0 {
            let stem = path.file_stem()?.to_string_lossy();
            format!("{stem}.{CACHE_TAG}.pyc")
        } else {
            let stem = path.file_stem()?.to_string_lossy();
            format!("{stem}.{CACHE_TAG}.opt-{}.pyc", options.optimize)
        };
        let mut locations = Vec::with_capacity(2);
        let mut always_written = false;
        let directory = path.parent()?;
        if let Some(prefix) = pycache_prefix(vm) {
            let absolute = if directory.is_absolute() {
                directory.to_path_buf()
            } else {
                std::env::current_dir().ok()?.join(directory)
            };
            let relative = absolute.strip_prefix("/").unwrap_or(absolute.as_path());
            locations.push(prefix.join(relative).join(&name));
        } else {
            let in_stdlib = STDLIB
                .as_deref()
                .is_some_and(|stdlib| canonical.starts_with(stdlib));
            if !in_stdlib {
                locations.push(directory.join("__pycache__").join(&name));
            }
            if let Some(user) = USER_CACHE.as_deref() {
                let hash = compiler::cache::fnv1a64(canonical.as_os_str().as_encoded_bytes());
                locations.push(user.join(format!("{hash:016x}-{name}")));
                always_written = in_stdlib;
            }
        }
        Some(Self {
            key,
            // The `.pyc` header keeps the low 32 bits, as importlib's `_pack_uint32`.
            source_mtime: u32::try_from(modified.as_secs() & 0xffff_ffff).ok()?,
            source_size: u32::try_from(metadata.len() & 0xffff_ffff).ok()?,
            importlib_filename: ts_codegen.is_none().then(|| filename.into()),
            locations,
            always_written,
        })
    }

    /// Whether [`Self::write`] may run: a standard-library entry in the user cache, else
    /// `not sys.dont_write_bytecode`.
    fn may_write(&self, vm: &mut VmThread) -> bool {
        self.always_written || may_write_bytecode(vm)
    }

    /// The `.pyc` header this entry's files carry.
    fn pyc_header(&self) -> [u8; 16] {
        let mut header = [0; 16];
        header[..4].copy_from_slice(&pyc_magic_number_token().to_le_bytes());
        header[8..12].copy_from_slice(&self.source_mtime.to_le_bytes());
        header[12..].copy_from_slice(&self.source_size.to_le_bytes());
        header
    }

    /// The first valid entry's unit and its file.
    ///
    /// The flag is true for a file this build wrote (no verification ran).
    ///
    /// A file x2 wrote carries a trailer equal to this entry's key and the blob's
    /// [`compiler::cache::checksum`]: only units that passed the verifier are written
    /// ([`Self::write`]), so its blob is decoded without verifying again (the strict decoder
    /// still rejects anything malformed; the verifier's temporary liveness graphs, most of a
    /// cached import's allocations, are not rebuilt on every start-up). A file without it
    /// (`py_compile`, `compileall`, pip's install-time compilation) is used when its timestamp
    /// header matches the source, as importlib would, and then decoded with the verifier.
    ///
    /// The `.pyc` header, the marshal marker with the blob's length, and the trailer's key are
    /// read before the blob: a stale entry costs those reads, not its body. Lookup stops at
    /// the first usable entry; a stale one does not end it, since a later location holds the
    /// entry a write could not put in the earlier one.
    fn read(&self) -> Option<(Blob, &Path, bool)> {
        use std::os::unix::fs::FileExt;

        /// The `.pyc` header, then `b'C'`, the code kind and the blob's `i32` length.
        const PREFIX: usize = 16 + 6;
        /// The trailer of a file x2 wrote: the key, then the blob's `u64` checksum.
        const CHECKSUM: usize = 8;
        let header = self.pyc_header();
        self.locations.iter().find_map(|location| {
            let file = File::open(location).ok()?;
            let size = usize::try_from(file.metadata().ok()?.len()).ok()?;
            let mut prefix = [0_u8; PREFIX];
            file.read_exact_at(&mut prefix, 0).ok()?;
            let (head, marker) = prefix.split_first_chunk::<16>()?;
            if head[..4] != header[..4] {
                return None;
            }
            let length = marshalled_unit_len(marker)?;
            let end = PREFIX.checked_add(length)?;
            let trailer = size.checked_sub(end)?;
            let ours = if trailer == self.key.len() + CHECKSUM {
                let mut stored = vec![0_u8; trailer];
                file.read_exact_at(&mut stored, u64::try_from(end).ok()?).ok()?;
                let (key, sum) = stored.split_at(self.key.len());
                if key != self.key.as_slice() {
                    return None;
                }
                Some(<[u8; CHECKSUM]>::try_from(sum).ok()?)
            } else if trailer == 0 && *head == header && self.importlib_filename.is_some() {
                None
            } else {
                // Another bytecode format's or source state's entry is stale.
                return None;
            };
            let mut bytes = vec![0_u8; length];
            file.read_exact_at(&mut bytes, PREFIX as u64).ok()?;
            // Only a file without a trailer is importlib's, checked with the verifier (its
            // decoded unit is short-lived: its small allocations come from scratch chunks).
            let usable = match ours {
                Some(sum) => sum == compiler::cache::checksum(&bytes).to_le_bytes(),
                None => self.importlib_filename.as_deref().is_some_and(|filename| {
                    gc::scratch(|| compiler::cache::decode(&bytes))
                        .is_ok_and(|unit| &*unit.filename == filename)
                }),
            };
            if !usable {
                return None;
            }
            let blob = Blob::new(bytes).ok()?;
            Some((blob, location.as_path(), ours.is_some()))
        })
    }

    /// Writes `blob`, a unit that passed the verifier, to the first location that accepts it
    /// and returns that file.
    fn write(&self, blob: &Blob) -> Option<&Path> {
        let blob = blob.bytes();
        let length = i32::try_from(blob.len()).ok()?;
        let mut bytes = self.pyc_header().to_vec();
        bytes.extend_from_slice(&[b'C', 0]);
        bytes.extend_from_slice(&length.to_le_bytes());
        bytes.extend_from_slice(blob);
        bytes.extend_from_slice(&self.key);
        bytes.extend_from_slice(&compiler::cache::checksum(blob).to_le_bytes());
        self.locations
            .iter()
            .find(|location| {
                // This format's first entry: clear out what older formats left behind.
                let user = USER_CACHE.as_deref();
                let fresh =
                    user.is_some_and(|user| location.parent() == Some(user) && !user.is_dir());
                let written = write_atomically(location, &bytes);
                if written
                    && fresh
                    && let Some(user) = user
                {
                    prune_user_cache(user);
                }
                written
            })
            .map(PathBuf::as_path)
    }
}

/// `sys.pycache_prefix` when it is a string (relative to the current directory).
fn pycache_prefix(vm: &mut VmThread) -> Option<PathBuf> {
    let sys = vm.sys_module();
    if sys.is_none() {
        return None;
    }
    let prefix = intern::intern_static(&mut vm.rt, "pycache_prefix")
        .and_then(|key| attribute::getattr_opt(&mut vm.rt, sys, key));
    let Ok(Some(prefix)) = prefix else {
        vm.rt.clear_exception();
        return None;
    };
    let prefix = PathBuf::from(Gc::<Str>::downcast(prefix)?.to_string());
    if prefix.is_absolute() {
        Some(prefix)
    } else {
        std::env::current_dir().ok().map(|cwd| cwd.join(prefix))
    }
}

/// `not sys.dont_write_bytecode` (false without `sys`).
fn may_write_bytecode(vm: &mut VmThread) -> bool {
    let sys = vm.sys_module();
    if sys.is_none() {
        return false;
    }
    let flag = intern::intern_static(&mut vm.rt, "dont_write_bytecode")
        .and_then(|key| attribute::getattr_opt(&mut vm.rt, sys, key))
        .and_then(|flag| flag.map_or(Ok(true), |flag| number::truthy(&mut vm.rt, flag)));
    if let Ok(flag) = flag {
        !flag
    } else {
        vm.rt.clear_exception();
        false
    }
}

/// Writes `bytes` to `target` through a temporary file in the same directory and a rename;
/// creates the directory (`__pycache__` only one level deep). Failures leave nothing behind.
fn write_atomically(target: &Path, bytes: &[u8]) -> bool {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let Some(directory) = target.parent() else {
        return false;
    };
    let created = if directory
        .file_name()
        .is_some_and(|name| name == "__pycache__")
    {
        match fs::create_dir(directory) {
            Ok(()) => true,
            Err(error) => error.kind() == std::io::ErrorKind::AlreadyExists,
        }
    } else {
        fs::create_dir_all(directory).is_ok()
    };
    let Some(name) = target.file_name() else {
        return false;
    };
    if !created {
        return false;
    }
    let temporary = directory.join(format!(
        ".{}.{}.{}.tmp",
        name.to_string_lossy(),
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    if fs::write(&temporary, bytes).is_ok() && fs::rename(&temporary, target).is_ok() {
        return true;
    }
    let _ = fs::remove_file(&temporary);
    false
}
