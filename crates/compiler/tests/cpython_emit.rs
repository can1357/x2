//! The CPython bytecode emitter (ADR 0181) against CPython 3.15.2's own output.
//!
//! Each `tests/cpython/NAME.py` has `NAME.jsonl`, written by CPython 3.15.2 with
//! `python3.15 tools/cpython_emit_golden.py write`: one line per code object nested in the
//! module's top-level functions, parents first. This test emits the same functions and
//! serializes them to the same format; a file whose lines differ fails, and the emitter's lines
//! are left in `target/cpython-emit/NAME.jsonl` for
//! `python3.15 tools/cpython_emit_golden.py diff NAME`, which prints both disassemblies.

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use compiler::Int;
use compiler::cpython::{CodeObject, Const, Fold, Options, UnaryKind, emit};
use frontend::ast::{Mod, Mode, Stmt};
use frontend::scope::ScopeKey;
use frontend::{parse, symtable};

/// Folds the exact integer and float cases the corpus uses; the runtime folds everything
/// else with Python's own arithmetic.
struct ExactFold;

impl Fold for ExactFold {
    fn binary(&mut self, nb_op: u32, left: &Const, right: &Const) -> Option<Const> {
        match (left, right) {
            (Const::Int(Int::Small(a)), Const::Int(Int::Small(b))) => {
                let (a, b) = (i128::from(*a), i128::from(*b));
                let value = match nb_op {
                    0 => a + b,
                    5 => a * b,
                    10 => a - b,
                    8 => {
                        let exponent = u32::try_from(b).ok()?;
                        a.checked_pow(exponent)?
                    }
                    _ => return None,
                };
                Some(Const::Int(Int::Small(i64::try_from(value).ok()?)))
            }
            // `1 + 2j`, `-1.5 - 2j`: the complex literals of match patterns.
            (Const::Int(Int::Small(_)) | Const::Float(_), Const::Complex { real, imag })
                if nb_op == 0 || nb_op == 10 =>
            {
                let left = match left {
                    Const::Int(Int::Small(value)) => *value as f64,
                    Const::Float(bits) => f64::from_bits(*bits),
                    _ => unreachable!("matched above"),
                };
                let sign = if nb_op == 0 { 1.0 } else { -1.0 };
                Some(Const::Complex {
                    real: (left + sign * f64::from_bits(*real)).to_bits(),
                    imag: (sign * f64::from_bits(*imag)).to_bits(),
                })
            }
            (Const::Float(a), Const::Float(b)) => {
                let (a, b) = (f64::from_bits(*a), f64::from_bits(*b));
                let value = match nb_op {
                    0 => a + b,
                    5 => a * b,
                    10 => a - b,
                    _ => return None,
                };
                Some(Const::Float(value.to_bits()))
            }
            _ => None,
        }
    }

    fn unary(&mut self, op: UnaryKind, operand: &Const) -> Option<Const> {
        match (op, operand) {
            (UnaryKind::Negative, Const::Int(Int::Small(value))) => {
                Some(Const::Int(Int::Small(value.checked_neg()?)))
            }
            (UnaryKind::Invert, Const::Int(Int::Small(value))) => {
                Some(Const::Int(Int::Small(!value)))
            }
            (UnaryKind::Positive, Const::Int(_) | Const::Float(_)) => Some(operand.clone()),
            (UnaryKind::Negative, Const::Float(bits)) => {
                Some(Const::Float((-f64::from_bits(*bits)).to_bits()))
            }
            (UnaryKind::Negative, Const::Complex { real, imag }) => Some(Const::Complex {
                real: (-f64::from_bits(*real)).to_bits(),
                imag: (-f64::from_bits(*imag)).to_bits(),
            }),
            _ => None,
        }
    }
}

/// Python's `json.dumps(text, ensure_ascii=True)` of a string given as code points.
fn json_str(out: &mut String, code_points: impl Iterator<Item = u32>) {
    out.push('"');
    for cp in code_points {
        match cp {
            0x22 => out.push_str("\\\""),
            0x5c => out.push_str("\\\\"),
            0x0a => out.push_str("\\n"),
            0x0d => out.push_str("\\r"),
            0x09 => out.push_str("\\t"),
            0x08 => out.push_str("\\b"),
            0x0c => out.push_str("\\f"),
            0x20..=0x7f => out.push(char::from_u32(cp).expect("ASCII")),
            0x1_0000.. => {
                let v = cp - 0x1_0000;
                let _ = write!(
                    out,
                    "\\u{:04x}\\u{:04x}",
                    0xd800 + (v >> 10),
                    0xdc00 + (v & 0x3ff)
                );
            }
            _ => {
                let _ = write!(out, "\\u{cp:04x}");
            }
        }
    }
    out.push('"');
}

fn json_text(out: &mut String, text: &str) {
    json_str(out, text.chars().map(u32::from));
}

/// Python's `float.hex()`.
fn float_hex(value: f64) -> String {
    if value.is_nan() {
        return "nan".into();
    }
    if value.is_infinite() {
        return if value < 0.0 { "-inf" } else { "inf" }.into();
    }
    let sign = if value.is_sign_negative() { "-" } else { "" };
    let bits = value.to_bits();
    let exponent = ((bits >> 52) & 0x7ff) as i64;
    let mantissa = bits & ((1 << 52) - 1);
    if exponent == 0 && mantissa == 0 {
        return format!("{sign}0x0.0p+0");
    }
    let (lead, exponent) = if exponent == 0 {
        (0, -1022)
    } else {
        (1, exponent - 1023)
    };
    let exp_sign = if exponent < 0 { '-' } else { '+' };
    format!(
        "{sign}0x{lead}.{mantissa:013x}p{exp_sign}{}",
        exponent.abs()
    )
}

/// The decimal digits of an integer constant.
fn int_text(value: &Int) -> String {
    match value {
        Int::Small(value) => value.to_string(),
        Int::Big {
            negative,
            magnitude,
        } => {
            let mut limbs: Vec<u32> = magnitude.to_vec();
            let mut chunks = Vec::new();
            while limbs.iter().any(|&limb| limb != 0) {
                let mut remainder = 0u64;
                for limb in limbs.iter_mut().rev() {
                    let current = (remainder << 32) | u64::from(*limb);
                    *limb = (current / 1_000_000_000) as u32;
                    remainder = current % 1_000_000_000;
                }
                chunks.push(remainder);
            }
            let mut text = String::from(if *negative { "-" } else { "" });
            let mut iter = chunks.iter().rev();
            if let Some(first) = iter.next() {
                let _ = write!(text, "{first}");
            }
            for chunk in iter {
                let _ = write!(text, "{chunk:09}");
            }
            text
        }
    }
}

fn json_const(out: &mut String, value: &Const) {
    match value {
        Const::None => out.push_str("\"None\""),
        Const::Ellipsis => out.push_str("\"...\""),
        Const::Bool(value) => out.push_str(if *value { "\"True\"" } else { "\"False\"" }),
        Const::Int(value) => {
            out.push_str("{\"int\":");
            json_text(out, &int_text(value));
            out.push('}');
        }
        Const::Float(bits) => {
            out.push_str("{\"float\":");
            json_text(out, &float_hex(f64::from_bits(*bits)));
            out.push('}');
        }
        Const::Complex { real, imag } => {
            out.push_str("{\"complex\":[");
            json_text(out, &float_hex(f64::from_bits(*real)));
            out.push(',');
            json_text(out, &float_hex(f64::from_bits(*imag)));
            out.push_str("]}");
        }
        Const::Str(text) => {
            out.push_str("{\"str\":");
            json_str(out, text.as_py_str().code_points());
            out.push('}');
        }
        Const::Bytes(bytes) => {
            out.push_str("{\"bytes\":");
            json_text(out, &hex(bytes));
            out.push('}');
        }
        Const::Tuple(items) => {
            out.push_str("{\"tuple\":");
            json_consts(out, items.iter().map(json_of).collect());
            out.push('}');
        }
        Const::FrozenSet(items) => {
            out.push_str("{\"frozenset\":");
            let mut encoded: Vec<String> = items.iter().map(json_of).collect();
            encoded.sort();
            json_consts(out, encoded);
            out.push('}');
        }
        Const::Slice(parts) => {
            out.push_str("{\"slice\":");
            json_consts(out, parts.iter().map(json_of).collect());
            out.push('}');
        }
        Const::Code(code) => {
            out.push_str("{\"code\":");
            json_text(out, &format!("{}@{}", code.qualname, code.firstlineno));
            out.push('}');
        }
    }
}

fn json_of(value: &Const) -> String {
    let mut out = String::new();
    json_const(&mut out, value);
    out
}

fn json_consts(out: &mut String, items: Vec<String>) {
    out.push('[');
    out.push_str(&items.join(","));
    out.push(']');
}

fn json_names<'a>(out: &mut String, names: impl Iterator<Item = &'a str>) {
    out.push('[');
    for (index, name) in names.enumerate() {
        if index > 0 {
            out.push(',');
        }
        json_text(out, name);
    }
    out.push(']');
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}

/// The golden line of `code`, then those of its nested code objects (depth first).
fn record(code: &CodeObject, lines: &mut Vec<String>) {
    let mut out = String::from("{\"qualname\":");
    json_text(&mut out, &code.qualname);
    let _ = write!(out, ",\"firstlineno\":{},\"name\":", code.firstlineno);
    json_text(&mut out, &code.name);
    let _ = write!(
        out,
        ",\"argcount\":{},\"posonlyargcount\":{},\"kwonlyargcount\":{},\"stacksize\":{},\"flags\":{}",
        code.argcount, code.posonlyargcount, code.kwonlyargcount, code.stacksize, code.flags
    );
    out.push_str(",\"varnames\":");
    json_names(&mut out, code.varnames());
    out.push_str(",\"cellvars\":");
    json_names(&mut out, code.cellvars());
    out.push_str(",\"freevars\":");
    json_names(&mut out, code.freevars());
    out.push_str(",\"names\":");
    json_names(&mut out, code.names.iter().map(|name| &**name));
    out.push_str(",\"consts\":");
    json_consts(&mut out, code.consts.iter().map(json_of).collect());
    let _ = write!(
        out,
        ",\"code\":\"{}\",\"linetable\":\"{}\",\"exceptiontable\":\"{}\"}}",
        hex(&code.code),
        hex(&code.linetable),
        hex(&code.exceptiontable)
    );
    lines.push(out);
    for value in &code.consts {
        if let Const::Code(nested) = value {
            record(nested, lines);
        }
    }
}

/// The emitter's lines for every top-level function of `source`.
fn emitted(source: &str, filename: &str) -> Vec<String> {
    let mut ast = parse::parse(source, Mode::Module).expect("corpus parses");
    let table = symtable::build(&mut ast).expect("corpus has a valid symbol table");
    let Mod::Module { body } = ast.root() else {
        unreachable!("module mode")
    };
    let mut lines = Vec::new();
    for &stmt in &ast[body] {
        if !matches!(
            ast[stmt],
            Stmt::FunctionDef { .. } | Stmt::AsyncFunctionDef { .. }
        ) {
            continue;
        }
        let scope = table
            .scope_for(ScopeKey::Function(stmt))
            .expect("functions have scopes");
        match emit(
            &ast,
            &table,
            scope,
            filename,
            Options::default(),
            &mut ExactFold,
        ) {
            Ok(code) => record(&code, &mut lines),
            Err(error) => {
                let mut out = String::from("{\"qualname\":");
                json_text(&mut out, &ast[table[scope].name]);
                let _ = write!(out, ",\"firstlineno\":{},\"error\":", table[scope].lineno);
                json_text(&mut out, &error.to_string());
                out.push('}');
                lines.push(out);
            }
        }
    }
    lines
}

/// Corpus files whose constants CPython folds beyond [`ExactFold`] (big integers, sequence
/// arithmetic): only the runtime's folding produces them, so they are checked through twins
/// (`target/release/x2 tools/cpython_emit_golden.py twins`), not here.
const RUNTIME_FOLDING: &[&str] = &["folding"];

fn corpus() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/cpython")
}

#[test]
fn emitter_matches_cpython() {
    let actual_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/cpython-emit");
    let mut sources: Vec<PathBuf> = fs::read_dir(corpus())
        .expect("corpus directory")
        .map(|entry| entry.expect("corpus entry").path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "py"))
        .collect();
    sources.sort();
    let mut failures = Vec::new();
    let (mut matched, mut total) = (0, 0);
    for source in &sources {
        let name = source
            .file_stem()
            .expect("file name")
            .to_string_lossy()
            .into_owned();
        if RUNTIME_FOLDING.contains(&name.as_str()) {
            continue;
        }
        let text = fs::read_to_string(source).expect("read corpus source");
        let golden = fs::read_to_string(source.with_extension("jsonl")).expect("read golden");
        let expected: Vec<&str> = golden.lines().collect();
        let actual = emitted(&text, &format!("{name}.py"));
        total += expected.len();
        matched += expected
            .iter()
            .filter(|line| actual.iter().any(|a| a == *line))
            .count();
        if actual != expected {
            fs::create_dir_all(&actual_dir).expect("create target/cpython-emit");
            let mut joined = actual.join("\n");
            joined.push('\n');
            fs::write(actual_dir.join(format!("{name}.jsonl")), joined).expect("write output");
            failures.push(name);
        }
    }
    eprintln!("{matched}/{total} code objects match CPython 3.15.2");
    assert!(
        failures.is_empty(),
        "{} differ from CPython; see `python3.15 tools/cpython_emit_golden.py diff NAME`",
        failures.join(", ")
    );
}
