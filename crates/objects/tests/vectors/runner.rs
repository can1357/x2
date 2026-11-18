//! Runs every record of `corpus/vectors/out/*.jsonl` against the registry and reports the
//! mismatches.
//!
//! Environment:
//!
//! - `X2_VECTORS_OPS=add,str.split`: run only these operations.
//! - `X2_VECTORS_FILES=int_arithmetic,str_methods`: run only these files (stems).
//! - `X2_VECTORS_SHOW=N`: mismatches printed per operation (default 5).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::{env, fs, thread};

use abi::Value;
use objects::Rt;
use objects::repr::repr;

use crate::json::Json;
use crate::registry::{Op, Registry};
use crate::support::{Runtime, describe_pending, text, with_roots};
use crate::typed::Typed;

/// Native stack of a worker thread; the runtime may use most of it before raising
/// `RecursionError`.
const WORKER_STACK_BYTES: usize = 64 << 20;
/// Native-stack budget of a worker's runtime.
const RUNTIME_STACK_BYTES: usize = 48 << 20;

/// What a record expects.
enum Expected {
    /// A result with this typed value and `repr`.
    Value(Typed, String),
    /// An exception of this class.
    Exception(String),
}

/// What an operation produced.
enum Actual {
    /// A result, its typed description and its `repr` (or why `repr` failed).
    Value(Typed, Result<String, String>),
    /// A raised exception class, with its message when lazily raised.
    Exception(String, String),
    /// The harness could not run the case.
    Broken(String),
}

/// Pass/fail counts and the first mismatches of one operation.
#[derive(Default)]
struct OpReport {
    passed: usize,
    failed: usize,
    shown: Vec<String>,
}

/// Everything one file contributed.
#[derive(Default)]
struct Report {
    ops: BTreeMap<String, OpReport>,
    unregistered: BTreeMap<String, usize>,
    broken: Vec<String>,
}

impl Report {
    fn merge(&mut self, other: Self) {
        for (name, op) in other.ops {
            let mine = self.ops.entry(name).or_default();
            mine.passed += op.passed;
            mine.failed += op.failed;
            mine.shown.extend(op.shown);
        }
        for (name, count) in other.unregistered {
            *self.unregistered.entry(name).or_default() += count;
        }
        self.broken.extend(other.broken);
    }
}

/// Run options from the environment.
struct Options {
    ops: Option<BTreeSet<String>>,
    files: Option<BTreeSet<String>>,
    show: usize,
}

impl Options {
    fn from_env() -> Self {
        let list = |name: &str| {
            env::var(name).ok().map(|text| {
                text.split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .collect()
            })
        };
        let show = env::var("X2_VECTORS_SHOW")
            .ok()
            .and_then(|text| text.parse().ok())
            .unwrap_or(5);
        Self {
            ops: list("X2_VECTORS_OPS"),
            files: list("X2_VECTORS_FILES"),
            show,
        }
    }

    fn wants_op(&self, name: &str) -> bool {
        self.ops.as_ref().is_none_or(|ops| ops.contains(name))
    }
}

/// The directory `cargo x vectors` writes, under the package directory Cargo names when the
/// test runs: it does not recompile the test for a target directory copied from another
/// checkout, whose compiled-in path names that checkout.
fn vectors_dir() -> PathBuf {
    env::var_os("CARGO_MANIFEST_DIR")
        .map_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")), PathBuf::from)
        .join("../../corpus/vectors/out")
}

/// The vector files to run, or the instruction to generate them.
fn vector_files(options: &Options) -> Result<Vec<PathBuf>, String> {
    let dir = vectors_dir();
    let missing = || {
        format!(
            "no vector files in {}: run `cargo x vectors` to generate corpus/vectors/out/*.jsonl",
            dir.display()
        )
    };
    let entries = fs::read_dir(&dir).map_err(|_| missing())?;
    let mut files: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "jsonl")
        })
        .collect();
    if files.is_empty() {
        return Err(missing());
    }
    files.sort();
    if let Some(wanted) = &options.files {
        files.retain(|path| {
            path.file_stem()
                .and_then(|stem| stem.to_str())
                .is_some_and(|stem| wanted.contains(stem))
        });
    }
    Ok(files)
}

/// The area file that should register `op`, for the "unregistered" message.
fn owning_area(op: &str) -> &'static str {
    match op {
        _ if op.starts_with("str.") || op.starts_with("bytes.") => "strings",
        "bit_length" | "int" | "float" | "int_parse" | "round" | "round_ndigits" => "numbers",
        "slice" | "slice_indices" | "list_assign" | "list_delete" | "sorted_pairs" => "sequences",
        _ => "core",
    }
}

/// Runs every selected vector file in parallel and returns the failure report, if any.
pub fn run() -> Result<String, String> {
    let options = Options::from_env();
    let registry = Registry::collect();
    if !registry.conflicts().is_empty() {
        return Err(registry.conflicts().join("\n"));
    }
    let files = vector_files(&options)?;
    let mut report = Report::default();
    thread::scope(|scope| {
        let workers: Vec<_> = files
            .iter()
            .map(|file| {
                let (registry, options) = (&registry, &options);
                thread::Builder::new()
                    .name(file.display().to_string())
                    .stack_size(WORKER_STACK_BYTES)
                    .spawn_scoped(scope, move || run_file(file, registry, options))
                    .expect("spawn vector worker")
            })
            .collect();
        for worker in workers {
            match worker.join() {
                Ok(file_report) => report.merge(file_report),
                Err(_) => report.broken.push(String::from("a vector worker panicked")),
            }
        }
    });
    summarize(&report, files.len())
}

/// Runs one file on a fresh runtime.
fn run_file(path: &Path, registry: &Registry, options: &Options) -> Report {
    let mut report = Report::default();
    let contents = match fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(error) => {
            report.broken.push(format!("{}: {error}", path.display()));
            return report;
        }
    };
    let mut runtime = Runtime::with_native_stack(RUNTIME_STACK_BYTES);
    for (number, line) in contents.lines().enumerate() {
        let place = format!(
            "{}:{}",
            path.file_name()
                .map_or_else(String::new, |n| n.to_string_lossy().into_owned()),
            number + 1
        );
        let record = match Json::parse(line) {
            Ok(record) => record,
            Err(error) => {
                report.broken.push(format!("{place}: {error}"));
                continue;
            }
        };
        let Some(name) = record.get("op").and_then(Json::as_str) else {
            report
                .broken
                .push(format!("{place}: record without \"op\""));
            continue;
        };
        if !options.wants_op(name) {
            continue;
        }
        let Some(op) = registry.get(name) else {
            *report.unregistered.entry(name.to_owned()).or_default() += 1;
            continue;
        };
        let outcome = run_record(&mut runtime, op, &record);
        let entry = report.ops.entry(name.to_owned()).or_default();
        match outcome {
            Ok(()) => entry.passed += 1,
            Err(mismatch) => {
                entry.failed += 1;
                if entry.shown.len() < options.show {
                    let args = record.get("args").map_or_else(String::new, Json::to_string);
                    entry
                        .shown
                        .push(format!("{place} {name}{args}\n      {mismatch}"));
                }
            }
        }
    }
    report
}

/// Runs one record; `Err` describes the mismatch.
fn run_record(rt: &mut Rt, op: &Op, record: &Json) -> Result<(), String> {
    let args = record
        .get("args")
        .and_then(Json::as_array)
        .ok_or("record without an \"args\" array")?
        .iter()
        .map(Typed::from_json)
        .collect::<Result<Vec<_>, _>>()?;
    if args.len() != op.arity {
        return Err(format!(
            "registered with arity {} but the record has {} arguments",
            op.arity,
            args.len()
        ));
    }
    let expected = parse_expected(record.get("out").ok_or("record without \"out\"")?)?;
    let actual = with_roots(rt, args.len(), |rt, slots| {
        for (slot, arg) in slots.iter_mut().zip(&args) {
            match arg.build(rt) {
                Ok(value) => *slot = value,
                Err(_) => {
                    return Actual::Broken(format!("building {arg} raised {}", take_pending(rt)));
                }
            }
        }
        if let Ok(value) = op.run(rt, slots) {
            observe(rt, value)
        } else {
            let message = describe_pending(rt);
            let class = rt
                .exception_class()
                .map(|class| class.display_name().to_string());
            rt.clear_exception();
            Actual::Exception(class.unwrap_or_default(), message)
        }
    });
    compare(&expected, &actual)
}

/// Describes a successful result: its typed value and `repr`.
fn observe(rt: &mut Rt, value: Value) -> Actual {
    if rt.is_pending() {
        return Actual::Broken(format!(
            "returned a value with {} pending",
            take_pending(rt)
        ));
    }
    let Ok(typed) = Typed::observe(rt, value) else {
        return Actual::Broken(format!("observing the result raised {}", take_pending(rt)));
    };
    let shown = match repr(rt, value) {
        Ok(text_value) => Ok(text(text_value)),
        Err(_) => Err(take_pending(rt)),
    };
    Actual::Value(typed, shown)
}

/// Describes and clears the pending exception.
fn take_pending(rt: &mut Rt) -> String {
    let text = describe_pending(rt);
    rt.clear_exception();
    text
}

/// Parses a record's `out`.
fn parse_expected(out: &Json) -> Result<Expected, String> {
    if let Some(name) = out.get("exception").and_then(Json::as_str) {
        return Ok(Expected::Exception(name.to_owned()));
    }
    let value = Typed::from_json(
        out.get("value")
            .ok_or("out without \"value\" or \"exception\"")?,
    )?;
    let shown = out
        .get("repr")
        .and_then(Json::as_str)
        .ok_or("out without \"repr\"")?;
    Ok(Expected::Value(value, shown.to_owned()))
}

/// `Ok` when the outcome matches the record.
fn compare(expected: &Expected, actual: &Actual) -> Result<(), String> {
    let matches = match (expected, actual) {
        (Expected::Value(value, shown), Actual::Value(typed, Ok(text))) => {
            value == typed && shown == text
        }
        (Expected::Exception(name), Actual::Exception(class, _)) => name == class,
        _ => false,
    };
    if matches {
        return Ok(());
    }
    let expected = match expected {
        Expected::Value(value, shown) => format!("{value}, repr {shown:?}"),
        Expected::Exception(name) => format!("raises {name}"),
    };
    let actual = match actual {
        Actual::Value(typed, Ok(text)) => format!("{typed}, repr {text:?}"),
        Actual::Value(typed, Err(error)) => format!("{typed}, repr raised {error}"),
        Actual::Exception(_, message) => format!("raises {message}"),
        Actual::Broken(why) => format!("harness: {why}"),
    };
    Err(format!("expected {expected}\n      actual   {actual}"))
}

/// `Ok` with a one-line summary when everything passed, `Err` with the full report.
fn summarize(report: &Report, files: usize) -> Result<String, String> {
    let total: usize = report.ops.values().map(|op| op.passed + op.failed).sum();
    let failed: usize = report.ops.values().map(|op| op.failed).sum();
    let mut out = String::new();
    for broken in &report.broken {
        let _ = writeln!(out, "harness error: {broken}");
    }
    for (name, count) in &report.unregistered {
        let _ = writeln!(
            out,
            "operation {name:?} ({count} records) has no implementation: register it in tests/vectors/areas/{}.rs",
            owning_area(name)
        );
    }
    for (name, op) in &report.ops {
        if op.failed == 0 {
            continue;
        }
        let _ = writeln!(
            out,
            "{name}: {} of {} records fail",
            op.failed,
            op.passed + op.failed
        );
        for shown in &op.shown {
            let _ = writeln!(out, "    {shown}");
        }
    }
    if out.is_empty() {
        return Ok(format!("{total} vector records in {files} files pass"));
    }
    let _ = writeln!(out, "{failed} of {total} records fail");
    Err(out)
}
