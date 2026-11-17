//! The JIT's decisions read no clock (docs/contracts/jit.md §10.5 "Determinism"): two runs of
//! one program print the same `--jit-dump=trace` sequence (recordings, aborts, installs, side
//! traces, retirements, links, the per-trace summaries), whatever the machine's load. Only
//! machine-code sizes may differ (they depend on the addresses constants load).

use std::process::Command;

/// Loops with side exits, a short inner loop, entry traces with calls and returns into a
/// generator expression, and a polymorphic call site: enough rules (side traces, stitching,
/// return links, short runs) to make a clock show.
const SOURCE: &str = "\
class A:
    def f(self, x):
        return x + 1

class B:
    def f(self, x):
        return x * 2

def quote(s):
    out = []
    for ch in s:
        out.append(ch if ch != 'a' else 'A')
    return ''.join(out)

def short(n):
    t = 0
    for i in range(n % 3):
        t += i
    return t

def main():
    objs = [A(), B(), A()]
    total = 0
    for i in range(3000):
        o = objs[i % 3]
        total += o.f(i) + short(i)
        if i % 7 == 0:
            total -= 1
    words = ['abc', 'banana', 'cab'] * 50
    for _ in range(40):
        text = ','.join(quote(w) + ':' for w in words)
        total += len(text)
    print(total)

main()
";

/// A dump line with its machine-code sizes masked: a constant's load takes fewer
/// instructions at some addresses than at others, and addresses change from run to run.
fn masked(line: &str) -> String {
    let words: Vec<&str> = line.split(' ').collect();
    words
        .iter()
        .enumerate()
        .map(|(index, word)| {
            let size = words
                .get(index + 1)
                .is_some_and(|next| next.starts_with("bytes"))
                && word.bytes().all(|byte| byte.is_ascii_digit());
            if size { "N" } else { word }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The `--jit-dump=trace` lines of one run, sizes masked.
fn trace_dump(path: &std::path::Path) -> (String, Vec<String>) {
    let output = Command::new(env!("CARGO_BIN_EXE_x2"))
        .args(["--jit=on", "--jit-dump=trace"])
        .arg(path)
        .env("PYTHONHASHSEED", "0")
        .output()
        .expect("run x2");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(output.status.success(), "x2 failed: {stderr}");
    let lines = stderr
        .lines()
        .filter(|line| line.starts_with("[jit]"))
        .map(masked)
        .collect();
    (String::from_utf8_lossy(&output.stdout).into_owned(), lines)
}

#[test]
fn two_runs_make_the_same_trace_decisions() {
    let path = std::env::temp_dir().join(format!("x2_jit_determinism_{}.py", std::process::id()));
    std::fs::write(&path, SOURCE).expect("write the program");
    let (first_out, first) = trace_dump(&path);
    let (second_out, second) = trace_dump(&path);
    let _ = std::fs::remove_file(&path);
    assert_eq!(first_out, second_out);
    assert!(
        first.iter().any(|line| line.contains("install side trace")),
        "the program grows side traces: {first:?}"
    );
    assert_eq!(first, second, "the two runs decided differently");
}
