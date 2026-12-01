//! Runs `WebAssembly` specification tests (`.wast` scripts converted by
//! `wasm-tools json-from-wast`) against this crate's engine.
//!
//! Usage: `cargo run -p wasm --release --example wast -- FILE.json ...`. Each JSON file's module
//! binaries are resolved relative to the file's directory. `corpus/tools/wasm_spec.py` fetches
//! the pinned testsuite, converts it and drives this runner; it lives outside `cargo test`
//! because it needs the external testsuite and converter.
//!
//! Every command prints one line on stdout, flushed before the next command starts, so a
//! driver can tell where a crash happened:
//!
//! ```text
//! FILE <path>
//! PASS <line>
//! FAIL <line> <command>: <reason>
//! SKIP <line> <command>: <reason>
//! DONE <passed> <failed> <skipped>
//! ```
//!
//! Supported commands: `module` (named or not), `register`, `action`, `assert_return` (`invoke`
//! and `get`; per-lane `nan:canonical`/`nan:arithmetic`), `assert_trap`, `assert_exhaustion`,
//! `assert_invalid`, `assert_malformed`, `assert_unlinkable` and `assert_uninstantiable`, against
//! the `spectest` host module. Text-format modules the converter could not encode (malformed
//! `module quote`s) are skipped. The process exits with status 1 when any command failed.

use std::cell::RefCell;
use std::collections::HashMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::rc::Rc;

use serde_json::Value;
use wasm::decode::decode_module;
use wasm::types::{GlobalType, Limits, TableType};
use wasm::validate::validate_module;
use wasm::{
    Engine, ExternVal, FuncType, Global, Imports, Instance, LinearMemory, Table, TrapCode, ValType,
    WasmError, WasmVal,
};

/// What one command did.
enum Outcome {
    /// It behaved as the script expects.
    Pass,
    /// It did not; the reason.
    Fail(String),
    /// It was not run; the reason.
    Skip(String),
}

/// An instantiated module, or why there is none.
type Slot = Result<Instance, String>;

/// The state of one script: the shared `spectest` instance, registered modules and the
/// instances later commands refer to.
struct Script {
    /// Directory the script's module files live in.
    dir: PathBuf,
    engine: Engine,
    /// `spectest` plus every `register`ed module's exports.
    imports: Imports,
    /// The most recent `module`.
    current: Option<Slot>,
    /// Modules by their `$name`.
    named: HashMap<String, Slot>,
}

impl Script {
    /// A fresh script whose module files are in `dir`.
    fn new(dir: PathBuf) -> Result<Self, WasmError> {
        Ok(Self {
            dir,
            engine: Engine::new(),
            imports: spectest()?,
            current: None,
            named: HashMap::new(),
        })
    }

    /// Runs one command.
    fn run(&mut self, command: &Value) -> Outcome {
        let kind = text(command, "type");
        let result = match kind {
            "module" => self.module(command),
            "register" => self.register(command),
            "action" => self.action(&command["action"]).map(drop),
            "assert_return" => self.assert_return(command),
            "assert_trap" => self.assert_trap(command, text(command, "text")),
            "assert_exhaustion" => self.assert_trap(command, TrapCode::StackOverflow.message()),
            "assert_invalid" | "assert_malformed" => return self.assert_rejected(command),
            "assert_unlinkable" => self.assert_instantiation_fails(command, true),
            "assert_uninstantiable" => self.assert_instantiation_fails(command, false),
            other => Err(format!("unsupported command `{other}`")),
        };
        match result {
            Ok(()) => Outcome::Pass,
            Err(reason) => Outcome::Fail(reason),
        }
    }

    /// The binary of the module file a command names: the converted binary for a text module
    /// that still parsed, `None` for a text module the converter could not encode.
    fn binary(&self, command: &Value) -> Result<Option<Vec<u8>>, String> {
        let file = match command["module_type"].as_str() {
            Some("text") => match command["binary_filename"].as_str() {
                Some(file) => file,
                None => return Ok(None),
            },
            _ => text(command, "filename"),
        };
        let path = self.dir.join(file);
        std::fs::read(&path)
            .map(Some)
            .map_err(|error| format!("cannot read {}: {error}", path.display()))
    }

    /// `module`: compiles and instantiates, making it the current (and maybe a named) module.
    fn module(&mut self, command: &Value) -> Result<(), String> {
        let slot = match self.binary(command) {
            Ok(Some(bytes)) => self.instantiate(&bytes),
            Ok(None) => Err("text module the converter could not encode".to_owned()),
            Err(error) => Err(error),
        };
        if let Some(name) = command["name"].as_str() {
            self.named.insert(name.to_owned(), slot.clone());
        }
        let result = slot.as_ref().map(drop).map_err(Clone::clone);
        self.current = Some(slot);
        result
    }

    /// Compiles and instantiates `bytes` against the script's imports.
    fn instantiate(&self, bytes: &[u8]) -> Slot {
        let module = self
            .engine
            .compile(bytes)
            .map_err(|error| format!("compile: {error}"))?;
        Instance::new(&module, &self.imports).map_err(|error| format!("instantiate: {error}"))
    }

    /// The instance a command addresses: the named one, else the current one.
    fn instance(&self, name: Option<&str>) -> Result<&Instance, String> {
        let slot = match name {
            Some(name) => self
                .named
                .get(name)
                .ok_or_else(|| format!("no module named {name}"))?,
            None => self.current.as_ref().ok_or("no module defined yet")?,
        };
        slot.as_ref()
            .map_err(|error| format!("module unavailable ({error})"))
    }

    /// `register`: makes a module's exports importable under the given module name.
    fn register(&mut self, command: &Value) -> Result<(), String> {
        let instance = self.instance(command["name"].as_str())?.clone();
        let as_name = text(command, "as");
        for export in instance.exports() {
            if let Some(val) = instance.export(&export.name) {
                self.imports.define(as_name, &export.name, val);
            }
        }
        Ok(())
    }

    /// Performs an `invoke` or `get` action.
    fn action(&self, action: &Value) -> Result<Result<Vec<WasmVal>, WasmError>, String> {
        let instance = self.instance(action["module"].as_str())?;
        let field = text(action, "field");
        match text(action, "type") {
            "invoke" => {
                let args = array(action, "args")
                    .iter()
                    .map(parse_arg)
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(instance.call(field, &args))
            }
            "get" => Ok(instance.global_get(field).map(|val| vec![val])),
            other => Err(format!("unsupported action `{other}`")),
        }
    }

    /// `assert_return`: the action returns the expected values.
    fn assert_return(&self, command: &Value) -> Result<(), String> {
        let actual = self
            .action(&command["action"])?
            .map_err(|error| format!("{}: {error}", describe_action(&command["action"])))?;
        let expected = array(command, "expected");
        if actual.len() != expected.len() {
            return Err(format!(
                "{}: expected {} results, got {}",
                describe_action(&command["action"]),
                expected.len(),
                actual.len()
            ));
        }
        for (i, (want, got)) in expected.iter().zip(&actual).enumerate() {
            if !matches(want, *got)? {
                return Err(format!(
                    "{}: result {i} is {}, expected {}",
                    describe_action(&command["action"]),
                    show(*got),
                    show_expected(want)
                ));
            }
        }
        Ok(())
    }

    /// `assert_trap`/`assert_exhaustion`: the action traps with the `expected` message.
    fn assert_trap(&self, command: &Value, expected: &str) -> Result<(), String> {
        let what = describe_action(&command["action"]);
        match self.action(&command["action"])? {
            Ok(results) => Err(format!(
                "{what}: returned [{}], expected trap `{expected}`",
                results
                    .iter()
                    .map(|val| show(*val))
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
            Err(WasmError::Trap(trap)) if trap_matches(expected, trap.code) => Ok(()),
            Err(error) => Err(format!(
                "{what}: failed with `{error}`, expected trap `{expected}`"
            )),
        }
    }

    /// `assert_invalid`/`assert_malformed`: decoding or validating the module fails.
    fn assert_rejected(&self, command: &Value) -> Outcome {
        let bytes = match self.binary(command) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => return Outcome::Skip("text module".to_owned()),
            Err(error) => return Outcome::Fail(error),
        };
        let accepted = decode_module(&bytes)
            .map_err(WasmError::from)
            .and_then(|module| validate_module(&module).map_err(WasmError::from));
        match accepted {
            Ok(_) => Outcome::Fail(format!(
                "module accepted, expected `{}`",
                text(command, "text")
            )),
            Err(_) => Outcome::Pass,
        }
    }

    /// `assert_unlinkable` (`link`: linking fails) / `assert_uninstantiable` (instantiation
    /// traps with the expected message): the module compiles but does not instantiate.
    fn assert_instantiation_fails(&self, command: &Value, link: bool) -> Result<(), String> {
        let bytes = self
            .binary(command)?
            .ok_or("text module the converter could not encode")?;
        let module = self
            .engine
            .compile(&bytes)
            .map_err(|error| format!("compile: {error}"))?;
        let expected = text(command, "text");
        match Instance::new(&module, &self.imports) {
            Ok(_) => Err(format!("module instantiated, expected `{expected}`")),
            Err(WasmError::Link(_)) if link => Ok(()),
            Err(WasmError::Trap(trap)) if !link && trap_matches(expected, trap.code) => Ok(()),
            Err(error) => Err(format!(
                "instantiate failed with `{error}`, expected `{expected}`"
            )),
        }
    }
}

/// The `spectest` module every script may import from.
fn spectest() -> Result<Imports, WasmError> {
    use ValType::{F32, F64, I32, I64};
    let mut imports = Imports::new();
    let prints: [(&str, &[ValType]); 7] = [
        ("print", &[]),
        ("print_i32", &[I32]),
        ("print_i64", &[I64]),
        ("print_f32", &[F32]),
        ("print_f64", &[F64]),
        ("print_i32_f32", &[I32, F32]),
        ("print_f64_f64", &[F64, F64]),
    ];
    for (name, params) in prints {
        imports.define_func(
            "spectest",
            name,
            FuncType::new(params, &[]),
            Box::new(|_, _, _| Ok(())),
        );
    }
    let globals = [
        ("global_i32", WasmVal::I32(666)),
        ("global_i64", WasmVal::I64(666)),
        ("global_f32", WasmVal::F32(666.6)),
        ("global_f64", WasmVal::F64(666.6)),
    ];
    for (name, val) in globals {
        let ty = GlobalType {
            val_type: val.val_type(),
            mutable: false,
        };
        imports.define("spectest", name, ExternVal::Global(Global::new(ty, val)?));
    }
    let table = Table::new(TableType {
        elem: ValType::FuncRef,
        limits: Limits {
            min: 10,
            max: Some(20),
        },
    })?;
    imports.define(
        "spectest",
        "table",
        ExternVal::Table(Rc::new(RefCell::new(table))),
    );
    let memory = LinearMemory::new(1, Some(2))?;
    imports.define(
        "spectest",
        "memory",
        ExternVal::Memory(Rc::new(RefCell::new(memory))),
    );
    Ok(imports)
}

/// Whether a trap with `code` satisfies a script expecting the message `expected` (the
/// testsuite's wording varies across revisions; a suffix like the element index is allowed).
fn trap_matches(expected: &str, code: TrapCode) -> bool {
    expected.starts_with(code.message())
        || (code == TrapCode::TableOutOfBounds && expected.starts_with("undefined element"))
}

/// The string field `key` of `value` (empty when absent).
fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or_default()
}

/// The array field `key` of `value` (empty when absent).
fn array<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value[key].as_array().map_or(&[], Vec::as_slice)
}

/// `invoke f(args)` / `get g` for messages.
fn describe_action(action: &Value) -> String {
    let args = array(action, "args")
        .iter()
        .map(show_expected)
        .collect::<Vec<_>>();
    match text(action, "type") {
        "invoke" => format!("invoke {}({})", text(action, "field"), args.join(", ")),
        kind => format!("{kind} {}", text(action, "field")),
    }
}

/// The `N` low bytes, little-endian, of the decimal integer `digits` (signed or unsigned:
/// two's complement either way). Floats are given by their bit patterns.
fn le_bytes<const N: usize>(digits: &str) -> Result<[u8; N], String> {
    let value: i128 = digits
        .parse()
        .map_err(|_| format!("bad number `{digits}`"))?;
    let mut out = [0; N];
    out.copy_from_slice(&value.to_le_bytes()[..N]);
    Ok(out)
}

/// Bytes per lane of a `v128` lane type.
fn lane_width(lane_type: &str) -> Result<usize, String> {
    match lane_type {
        "i8" => Ok(1),
        "i16" => Ok(2),
        "i32" | "f32" => Ok(4),
        "i64" | "f64" => Ok(8),
        other => Err(format!("unknown lane type `{other}`")),
    }
}

/// The lane width and per-lane texts of a `v128` given as lanes of `lane_type`.
fn v128_lanes(value: &Value) -> Result<(usize, Vec<&str>), String> {
    let width = lane_width(text(value, "lane_type"))?;
    let lanes: Vec<&str> = array(value, "value")
        .iter()
        .map(|lane| lane.as_str().unwrap_or_default())
        .collect();
    if lanes.len() * width != 16 {
        return Err(format!("v128 with {} lanes of {width} bytes", lanes.len()));
    }
    Ok((width, lanes))
}

/// The bytes of a `v128` argument given as integer lanes or float lanes' bits.
fn v128_arg(value: &Value) -> Result<u128, String> {
    let (width, lanes) = v128_lanes(value)?;
    let mut bytes = [0; 16];
    for (chunk, lane) in bytes.chunks_exact_mut(width).zip(lanes) {
        chunk.copy_from_slice(&le_bytes::<16>(lane)?[..width]);
    }
    Ok(u128::from_le_bytes(bytes))
}

/// An argument value.
fn parse_arg(value: &Value) -> Result<WasmVal, String> {
    let digits = text(value, "value");
    Ok(match text(value, "type") {
        "i32" => WasmVal::I32(i32::from_le_bytes(le_bytes(digits)?)),
        "i64" => WasmVal::I64(i64::from_le_bytes(le_bytes(digits)?)),
        "f32" => WasmVal::F32(f32::from_bits(u32::from_le_bytes(le_bytes(digits)?))),
        "f64" => WasmVal::F64(f64::from_bits(u64::from_le_bytes(le_bytes(digits)?))),
        "v128" => WasmVal::V128(v128_arg(value)?),
        "funcref" if digits == "null" => WasmVal::FuncRef(None),
        "externref" if digits == "null" => WasmVal::ExternRef(None),
        "externref" => WasmVal::ExternRef(Some(extern_handle(digits)?)),
        other => return Err(format!("unsupported argument `{other} {digits}`")),
    })
}

/// The handle standing for the host reference `ref.extern N`: `N + 1`, as handle 0 is null.
fn extern_handle(digits: &str) -> Result<u64, String> {
    digits
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_add(1))
        .ok_or_else(|| format!("bad externref `{digits}`"))
}

/// Whether the float or integer lane `actual` (little-endian) matches `expected`: the same
/// bits, or a `NaN` of the expected kind.
fn lane_matches(expected: &str, actual: &[u8]) -> Result<bool, String> {
    let (quiet, exponent) = match actual.len() {
        4 => (1u64 << 22, 0xffu64 << 23),
        8 => (1u64 << 51, 0x7ffu64 << 52),
        _ => (0, 0),
    };
    let mut bits = [0; 8];
    bits[..actual.len()].copy_from_slice(actual);
    let magnitude = u64::from_le_bytes(bits) & !(1u64 << (actual.len() * 8 - 1));
    match expected {
        // Exponent all ones, only the quiet bit of the significand set, either sign.
        "nan:canonical" if exponent != 0 => Ok(magnitude == exponent | quiet),
        // Exponent all ones and the quiet bit set, any other payload and sign.
        "nan:arithmetic" if exponent != 0 => Ok(magnitude & (exponent | quiet) == exponent | quiet),
        _ => Ok(le_bytes::<16>(expected)?[..actual.len()] == *actual),
    }
}

/// Whether `actual` matches the expected value `expected`.
fn matches(expected: &Value, actual: WasmVal) -> Result<bool, String> {
    let want = text(expected, "value");
    Ok(match (text(expected, "type"), actual) {
        ("i32", WasmVal::I32(v)) => lane_matches(want, &v.to_le_bytes())?,
        ("i64", WasmVal::I64(v)) => lane_matches(want, &v.to_le_bytes())?,
        ("f32", WasmVal::F32(v)) => lane_matches(want, &v.to_bits().to_le_bytes())?,
        ("f64", WasmVal::F64(v)) => lane_matches(want, &v.to_bits().to_le_bytes())?,
        ("v128", WasmVal::V128(v)) => {
            let (width, lanes) = v128_lanes(expected)?;
            let actual = v.to_le_bytes();
            for (lane, chunk) in lanes.into_iter().zip(actual.chunks_exact(width)) {
                if !lane_matches(lane, chunk)? {
                    return Ok(false);
                }
            }
            true
        }
        ("funcref", WasmVal::FuncRef(handle)) => (want == "null") == handle.is_none(),
        ("externref", WasmVal::ExternRef(None)) => want == "null",
        ("externref", WasmVal::ExternRef(Some(handle))) => {
            want != "null" && extern_handle(want)? == handle
        }
        _ => false,
    })
}

/// `actual` for messages.
fn show(actual: WasmVal) -> String {
    match actual {
        WasmVal::I32(v) => format!("i32:{v}"),
        WasmVal::I64(v) => format!("i64:{v}"),
        WasmVal::F32(v) => format!("f32:{v} (0x{:08x})", v.to_bits()),
        WasmVal::F64(v) => format!("f64:{v} (0x{:016x})", v.to_bits()),
        WasmVal::V128(v) => format!("v128:{}", hex_bytes(&v.to_le_bytes())),
        WasmVal::FuncRef(handle) => format!(
            "funcref:{}",
            handle.map_or_else(|| "null".to_owned(), |h| format!("0x{h:x}"))
        ),
        WasmVal::ExternRef(handle) => format!(
            "externref:{}",
            handle.map_or_else(|| "null".to_owned(), |h| (h - 1).to_string())
        ),
    }
}

/// An expected value or argument for messages.
fn show_expected(expected: &Value) -> String {
    let ty = text(expected, "type");
    match &expected["value"] {
        Value::Array(lanes) => {
            let lanes = lanes
                .iter()
                .map(|lane| lane.as_str().unwrap_or_default())
                .collect::<Vec<_>>();
            format!("v128:{}x[{}]", text(expected, "lane_type"), lanes.join(" "))
        }
        value => format!("{ty}:{}", value.as_str().unwrap_or_default()),
    }
}

/// Bytes in memory order as hex, lane 0 first.
fn hex_bytes(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Runs the script `path`, printing one line per command; returns whether all passed.
fn run_file(path: &Path, out: &mut impl Write) -> io::Result<bool> {
    writeln!(out, "FILE {}", path.display())?;
    let parsed = std::fs::read(path)
        .map_err(|error| error.to_string())
        .and_then(|bytes| {
            serde_json::from_slice::<Value>(&bytes).map_err(|error| error.to_string())
        });
    let dir = path
        .parent()
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
    let script = parsed.and_then(|json| {
        Script::new(dir)
            .map(|script| (json, script))
            .map_err(|error| error.to_string())
    });
    let (json, mut script) = match script {
        Ok(loaded) => loaded,
        Err(error) => {
            writeln!(out, "FAIL 0 load: {error}")?;
            writeln!(out, "DONE 0 1 0")?;
            return Ok(false);
        }
    };
    let (mut passed, mut failed, mut skipped) = (0, 0, 0);
    for command in array(&json, "commands") {
        let line = &command["line"];
        let kind = text(command, "type");
        match script.run(command) {
            Outcome::Pass => {
                passed += 1;
                writeln!(out, "PASS {line}")?;
            }
            Outcome::Fail(reason) => {
                failed += 1;
                writeln!(out, "FAIL {line} {kind}: {}", reason.replace('\n', " "))?;
            }
            Outcome::Skip(reason) => {
                skipped += 1;
                writeln!(out, "SKIP {line} {kind}: {reason}")?;
            }
        }
        out.flush()?;
    }
    writeln!(out, "DONE {passed} {failed} {skipped}")?;
    out.flush()?;
    Ok(failed == 0)
}

fn main() -> io::Result<ExitCode> {
    let files: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    if files.is_empty() {
        eprintln!("usage: wast FILE.json ...");
        return Ok(ExitCode::from(2));
    }
    let mut out = io::stdout().lock();
    let mut all_passed = true;
    for file in &files {
        all_passed &= run_file(file, &mut out)?;
    }
    Ok(if all_passed {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}
