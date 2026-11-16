//! Runtime source decoding and compilation, shared by imports, the CLI and dynamic code.
//!
//! Decoding owns PEP 263/BOM/newline policy; parsing never decodes its input again. Byte
//! compilation audits the original bytes, file compilation audits None, and decoding or
//! the already-decoded compilation core does not itself emit a compile event.
//! Direct CLI files use the stateless codec bridge; differences in a user codec's
//! incremental decoder (including a missing incremental decoder) are outside this bridge.
//! Source-loader inspection also uses Bytes policy, so malformed/custom-codec `get_source`
//! edges share compilation's exception wrapping and generated-NUL truncation.
use abi::Value;
use compiler::{CodeUnit, Options};
use frontend::ast::Mode;
use frontend::lex::{self, DecodeError, DecodeOptions, SourceKind};
use frontend::{SyntaxError, SyntaxErrorKind, parse, symtable};
use objects::string::Str;
use objects::{
    Exc, Gc, PyResult, Raised, Rt, attribute, buffer, bytes, call, exceptions, int, intern, number,
    repr, string, tuple,
};

use crate::VmThread;

/// Decodes source using the interpreter's codec registry and the entry point's policy.
pub fn decode(
    vm: &mut VmThread,
    raw: &[u8],
    filename: &str,
    kind: SourceKind<'_>,
) -> PyResult<String> {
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
        Ok(text) => Ok(text.into_owned()),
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

/// Compiles module bytes (the compile(bytes)/importlib path), including its compile audit.
pub fn compile(
    vm: &mut VmThread,
    raw: &[u8],
    filename: &str,
    options: &Options,
) -> PyResult<CodeUnit> {
    if !raw.contains(&0) {
        let source = bytes::from_bytes(&mut vm.rt, raw)?;
        let filename_value = string::from_str(&mut vm.rt, filename)?;
        vm.audit("compile", &[source, filename_value])?;
    }
    let text = decode(vm, raw, filename, SourceKind::Bytes)?;
    compile_text(vm, &text, filename, options)
}

/// Compiles a CLI script, auditing before decoding and using direct-file diagnostics.
pub fn compile_file(
    vm: &mut VmThread,
    raw: &[u8],
    filename: &str,
    options: &Options,
) -> PyResult<CodeUnit> {
    let filename_value = string::from_str(&mut vm.rt, filename)?;
    vm.audit("compile", &[Value::NONE, filename_value])?;
    let text = decode(vm, raw, filename, SourceKind::File { filename })?;
    compile_text(vm, &text, filename, options)
}

/// Compiles already-decoded, normalized module text; its caller owns compile auditing.
pub fn compile_text(
    vm: &mut VmThread,
    text: &str,
    filename: &str,
    options: &Options,
) -> PyResult<CodeUnit> {
    let result = (|| {
        let mut ast = parse::parse(text, Mode::Module)?;
        let symbols = symtable::build_with_options(
            &mut ast,
            symtable::SymtableOptions {
                future_annotations: options.future_annotations,
                top_level_await: options.top_level_await,
            },
        )?;
        compiler::compile_with_options(&ast, &symbols, filename, *options)
    })();
    result.map_err(|error| syntax_error(vm, error, text, filename))
}

/// Raises a parser/symtable/compiler `SyntaxError` using its already-decoded source text.
pub fn syntax_error(vm: &mut VmThread, error: SyntaxError, text: &str, filename: &str) -> Raised {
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
    let offset = text
        .get(start..lo)
        .map_or(0, |prefix| prefix.chars().count()) as i64
        + 1;
    let mut end_offset = text
        .get(start..hi)
        .map_or(offset - 1, |prefix| prefix.chars().count() as i64)
        + 1;
    let unterminated = error.message.starts_with("unterminated ");
    let line = if unterminated {
        line.trim_end_matches('\n').to_owned()
    } else if line.ends_with('\n') {
        line.to_owned()
    } else {
        format!("{line}\n")
    };
    if error.message.ends_with("was never closed") {
        end_offset = 0;
    } else if unterminated {
        end_offset = offset;
    } else if end_offset == offset {
        end_offset += 1;
    }
    raise_syntax(
        &mut vm.rt,
        &error,
        Some(Location {
            filename,
            line: i64::from(error.line),
            offset,
            text: Some(&line),
            end_line: Some(i64::from(error.line)),
            end_offset: Some(end_offset),
        }),
    )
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
    let argument = if let Some(location) = location {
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
        let location = tuple::from_slice(rt, &fields)?;
        objects::ErrArg::Args(tuple::from_slice(rt, &[message, location])?)
    } else {
        objects::ErrArg::Value(message)
    };
    let kind = match kind {
        SyntaxErrorKind::Syntax => Exc::SyntaxError,
        SyntaxErrorKind::Indentation => Exc::IndentationError,
        SyntaxErrorKind::Tab => Exc::TabError,
    };
    let class = rt.ty(kind.builtin());
    exceptions::materialize(rt, class, argument)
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
        if matches!(kind, SourceKind::File { .. })
            || error.message.as_ref() == "source code string cannot contain null bytes"
        {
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
            return Err(vm.rt.raise(Exc::LookupError, format_args!("'{encoding}' is not a text encoding; use codecs.decode() to handle arbitrary codecs")));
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
    let exception = vm.rt.take_exception();
    if !wrapped {
        *propagated = Some(exception);
        return DecodeError::Other { message: "".into() };
    }
    if file && !invalid {
        return DecodeError::Other { message: "".into() };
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
