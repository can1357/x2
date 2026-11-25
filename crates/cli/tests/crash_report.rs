//! The crash handler (`crates/cli/src/crash.rs`): a fatal signal prints a report with the
//! native and guest frames intertwined and saves a minidump and a JIT record, then the process
//! still dies of the signal; deliberate crashes stay quiet.

#![cfg(all(
    any(target_os = "macos", target_os = "linux"),
    any(target_arch = "aarch64", target_arch = "x86_64"),
))]

mod support;

use std::os::unix::process::ExitStatusExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// A fresh directory for one test's crash files.
fn crash_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("x2_crash_{tag}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create the crash directory");
    dir
}

/// Runs x2 on `source` (written as `name` in `dir`) with `args`; its output.
fn run(dir: &Path, name: &str, source: &str, args: &[&str]) -> Output {
    let path = dir.join(name);
    std::fs::write(&path, source).expect("write the program");
    Command::new(support::x2())
        .args(args)
        .arg(&path)
        .env("X2_CRASH_DIR", dir)
        .env("NO_COLOR", "1")
        .env_remove("X2_CRASH_HANDLER")
        .output()
        .expect("run x2")
}

/// The crash files `dir` holds: the minidump and the JIT record.
fn crash_files(dir: &Path) -> (Option<PathBuf>, Option<PathBuf>) {
    let mut dump = None;
    let mut record = None;
    for entry in std::fs::read_dir(dir).expect("list the crash directory") {
        let path = entry.expect("directory entry").path();
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        if name.ends_with(".dmp") {
            dump = Some(path);
        } else if name.ends_with(".jit.pb") {
            record = Some(path);
        }
    }
    (dump, record)
}

/// The length-delimited fields of the protobuf message `bytes` (numbers and payloads),
/// skipping varints: the record holds nothing else.
fn fields(mut bytes: &[u8]) -> Vec<(u32, &[u8])> {
    fn varint(bytes: &mut &[u8]) -> u64 {
        let mut value = 0;
        let mut shift = 0;
        loop {
            let (&byte, rest) = bytes.split_first().expect("truncated varint");
            *bytes = rest;
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return value;
            }
            shift += 7;
        }
    }
    let mut out = Vec::new();
    while !bytes.is_empty() {
        let key = varint(&mut bytes);
        let field = (key >> 3) as u32;
        match key & 7 {
            0 => {
                varint(&mut bytes);
            }
            2 => {
                let len = varint(&mut bytes) as usize;
                let (payload, rest) = bytes.split_at(len);
                out.push((field, payload));
                bytes = rest;
            }
            wire => panic!("unexpected wire type {wire} for field {field}"),
        }
    }
    out
}

/// The payloads of field `number` of `message`.
fn submessages(message: &[u8], number: u32) -> Vec<&[u8]> {
    fields(message)
        .into_iter()
        .filter_map(|(found, payload)| (found == number).then_some(payload))
        .collect()
}

/// The string field `number` of `message` (empty when absent).
fn string(message: &[u8], number: u32) -> String {
    submessages(message, number)
        .first()
        .map_or_default(|bytes| String::from_utf8_lossy(bytes).into_owned())
}

/// The index of the first stderr line containing `needle`, after line `from`.
fn line_of(lines: &[&str], needle: &str, from: usize) -> usize {
    lines
        .iter()
        .skip(from)
        .position(|line| line.contains(needle))
        .map_or_else(
            || panic!("no line with {needle:?} in:\n{}", lines.join("\n")),
            |at| at + from,
        )
}

/// A read of address 8 through ctypes inside a key function `sorted` calls: two driver
/// activations with Rust in between. (Address 0 would trip a debug build's `from_raw_parts`
/// precondition check, a panic.)
const NESTED: &str = "\
import ctypes

def leaf(n):
    return ctypes.string_at(n, 1)

def key(item):
    return leaf(8)

print(sorted([3, 1, 2], key=key))
";

#[test]
fn a_fault_reports_guest_frames_where_rust_entered_them_and_saves_both_files() {
    let dir = crash_dir("nested");
    let output = run(&dir, "nested.py", NESTED, &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.signal(),
        Some(libc::SIGSEGV),
        "x2 must still die of the signal:\n{stderr}"
    );
    let lines: Vec<&str> = stderr.lines().collect();
    let crashed = line_of(&lines, "x2 crashed: SIGSEGV", 0);
    let stack = line_of(&lines, "Stack (most recent call first):", crashed);
    let leaf = line_of(&lines, "py  leaf (", stack);
    let key = line_of(&lines, "py  key (", leaf);
    let module = line_of(&lines, "py  <module> (", key);
    assert!(
        lines[leaf + 1].contains("return ctypes.string_at(n, 1)"),
        "the source line follows the frame:\n{stderr}"
    );
    // `key` runs in a driver `sorted` entered: native frames separate it from `<module>`.
    assert!(
        lines[key + 1..module]
            .iter()
            .any(|line| line.trim_start().starts_with('#')),
        "no native frame between the activations:\n{stderr}"
    );
    // The innermost Rust frames come before the innermost guest frame.
    assert!(
        lines[stack + 1].trim_start().starts_with("#0"),
        "the stack starts with the faulting native frame:\n{stderr}"
    );
    line_of(&lines, "Registers (", module);
    line_of(&lines, "Bytecode of string_at (", module);

    let (dump, record) = crash_files(&dir);
    let dump = std::fs::read(dump.expect("a minidump")).expect("read the minidump");
    assert_eq!(&dump[..4], b"MDMP", "the minidump signature");
    let record = std::fs::read(record.expect("a JIT record")).expect("read the JIT record");
    let fault = submessages(&record, 2);
    assert_eq!(string(fault[0], 1), "SIGSEGV");
    let guests: Vec<String> = submessages(&record, 3)
        .into_iter()
        .flat_map(|frame| submessages(frame, 2))
        .map(|guest| string(guest, 2))
        .collect();
    assert_eq!(
        guests,
        ["string_at", "leaf", "key", "<module>"],
        "the record's guest frames"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A JavaScript loop hot enough for the baseline tier whose native call faults on its last
/// iteration (`bun:ffi`'s `read.u8` of address 8).
const HOT_JS: &str = "\
import { read, ptr } from \"bun:ffi\";

function sum(p) {
  let total = 0;
  for (let i = 0; i < 5000; i++) total += read.u8(i === 4999 ? 8 : p);
  return total;
}

console.log(sum(ptr(new Uint8Array([7]))));
";

#[test]
fn a_fault_in_jit_code_names_the_function_and_the_bytecode_it_runs() {
    let dir = crash_dir("jit");
    let output = run(&dir, "hot.js", HOT_JS, &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.signal(), Some(libc::SIGSEGV), "{stderr}");
    let lines: Vec<&str> = stderr.lines().collect();
    let baseline = line_of(&lines, "[jit] baseline sum (", 0);
    assert!(
        lines[baseline + 1].contains("baseline code of pc"),
        "the JIT frame names the bytecode it runs:\n{stderr}"
    );
    let sum = line_of(&lines, "js  sum (", baseline);
    line_of(&lines, "js  <module> (", sum);
    line_of(&lines, "where baseline code runs", sum);

    let (_, record) = crash_files(&dir);
    let record = std::fs::read(record.expect("a JIT record")).expect("read the JIT record");
    let jit = submessages(&record, 4);
    assert_eq!(jit.len(), 1, "the record has the JIT state");
    let titles: Vec<String> = submessages(jit[0], 5)
        .into_iter()
        .map(|region| string(region, 3))
        .collect();
    assert!(
        titles
            .iter()
            .any(|title| title.starts_with("baseline sum (")),
        "the record lists the function's code: {titles:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_deliberate_crash_ends_the_process_without_a_report() {
    let dir = crash_dir("deliberate");
    let output = run(
        &dir,
        "deliberate.py",
        "import faulthandler\nfaulthandler._sigsegv()\n",
        &[],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.signal(), Some(libc::SIGSEGV), "{stderr}");
    assert!(
        !stderr.contains("x2 crashed"),
        "a report for a deliberate crash:\n{stderr}"
    );
    assert_eq!(crash_files(&dir), (None, None));
    let _ = std::fs::remove_dir_all(&dir);
}

/// A fault signal the process sends itself (`os.kill`, `signal.raise_signal`) is not a crash:
/// the default action ends the process, with no report and no files, as in CPython. On Darwin
/// a sent `SIGILL` carries a fault code and the interrupted pc as its address, like an illegal
/// instruction right after the system call that sent it.
#[test]
fn a_fatal_signal_the_process_sends_itself_ends_it_without_a_report() {
    let dir = crash_dir("sent");
    let signals = [
        ("SIGSEGV", libc::SIGSEGV),
        ("SIGBUS", libc::SIGBUS),
        ("SIGILL", libc::SIGILL),
        ("SIGFPE", libc::SIGFPE),
        ("SIGTRAP", libc::SIGTRAP),
    ];
    for (name, signal) in signals {
        for send in [
            "os.kill(os.getpid(), signal.{name})",
            "signal.raise_signal(signal.{name})",
        ] {
            let send = send.replace("{name}", name);
            let source = format!("import os, signal\n{send}\nprint('survived')\n");
            let output = run(&dir, "sent.py", &source, &[]);
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(
                output.status.signal(),
                Some(signal),
                "{send}: {:?}\n{stdout}{stderr}",
                output.status
            );
            assert!(
                !stderr.contains("x2 crashed"),
                "a report for {send}:\n{stderr}"
            );
            assert_eq!(crash_files(&dir), (None, None), "{send}");
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}
