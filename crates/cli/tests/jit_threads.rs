//! Traces under threads (docs/design/threads.md §7): four threads compile and run hot loops
//! under `--jit-stress --thread-stress`, so hand-offs happen inside traces' helper calls and
//! during recordings, while a 1 MiB machine-code limit forces flushes, which retire the code
//! of parked threads' activations instead of waiting for them; every result must match the
//! interpreter's, and new traces install while a thread is parked inside an old one.

mod support;

use std::fmt::Write as _;
use std::process::Command;

/// Four threads, each making 400 fresh functions with one hot loop and calling each once.
const SOURCE: &str = "\
import threading

SRC = '''
def work{n}(m):
    s = 0
    for i in range(m):
        if i % 3:
            s += i * {n}
        else:
            s -= i
    return s
'''

def make(n):
    ns = {}
    exec(SRC.format(n=n), ns)
    return ns['work%d' % n]

results = {}

def runner(k):
    total = 0
    for n in range(400):
        total += make(k * 1000 + n)(300)
    results[k] = total

threads = [threading.Thread(target=runner, args=(k,)) for k in range(4)]
for t in threads:
    t.start()
for t in threads:
    t.join()
for k in range(4):
    print(k, results[k])
";

#[test]
fn traces_stay_correct_across_thread_hand_offs_and_flushes() {
    let path = std::env::temp_dir().join(format!("x2_jit_threads_{}.py", std::process::id()));
    std::fs::write(&path, SOURCE).expect("write the program");
    let output = Command::new(support::x2())
        .args([
            "--jit=on",
            "--baseline=off",
            "--jit-stress",
            "--thread-stress",
            "--jit-maxmcode=1",
        ])
        .arg(&path)
        .env("PYTHONHASHSEED", "0")
        .output()
        .expect("run x2");
    let _ = std::fs::remove_file(&path);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "x2 failed: {stderr}");
    // work_n(300) = n * (sum of i not divisible by 3) - (sum of multiples of 3).
    let (plus, minus) = (0..300_i64).fold((0, 0), |(plus, minus), i| {
        if i % 3 == 0 {
            (plus, minus + i)
        } else {
            (plus + i, minus)
        }
    });
    let expected = (0..4_i64).fold(String::new(), |mut expected, k| {
        let total: i64 = (0..400).map(|n| (k * 1000 + n) * plus - minus).sum();
        writeln!(expected, "{k} {total}").expect("write to a String");
        expected
    });
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        expected,
        "stderr: {stderr}"
    );
}

/// One thread parks inside a trace for 3 s (`time.sleep` in a `sorted` key called from the
/// traced loop), while another overflows a 1 MiB machine-code area and keeps compiling.
const PARKED: &str = "\
import threading, time

def key(i, n=3000, pause=3.0):
    if i == n - 1:
        time.sleep(pause)
    return i

def sleeper(n, pause):
    s = 0
    for i in range(n):
        s += sorted((i,), key=key)[0]
    return s

SRC = '''
def work{n}(m):
    s = 0
    for i in range(m):
        if i % 3:
            s += i * {n}
        else:
            s -= i
    return s
'''

def make(n):
    ns = {}
    exec(SRC.format(n=n), ns)
    return ns['work%d' % n]

results = {}

def parked():
    results['sleeper'] = sleeper(3000, 3.0)

def compiler():
    time.sleep(0.5)
    total = 0
    for n in range(1500):
        total += make(n)(300)
    results['compiler'] = total

a = threading.Thread(target=parked)
b = threading.Thread(target=compiler)
a.start(); b.start(); a.join(); b.join()
print(results['sleeper'], results['compiler'])
";

#[test]
fn a_parked_trace_does_not_block_new_traces_after_a_flush() {
    let path = std::env::temp_dir().join(format!("x2_jit_parked_{}.py", std::process::id()));
    std::fs::write(&path, PARKED).expect("write the program");
    let output = Command::new(support::x2())
        .args([
            "--jit=on",
            "--baseline=off",
            "--jit-maxmcode=1",
            "--jit-dump=trace",
        ])
        .arg(&path)
        .env("PYTHONHASHSEED", "0")
        .output()
        .expect("run x2");
    let _ = std::fs::remove_file(&path);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "x2 failed: {stderr}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "4498500 33705225000\n"
    );
    // The sleeper's trace is entered once and runs for the whole sleep.
    assert!(
        stderr.contains("Loop at sleeper"),
        "the sleeper's loop is traced"
    );
    // After the first flush (while the sleeper is parked in its trace) traces still install:
    // the flush retired the busy generation instead of waiting for it.
    let after_flush = stderr
        .split_once("[jit] flush (machine-code area full)\n")
        .map_or("", |(_, rest)| rest);
    assert!(!after_flush.is_empty(), "the area overflowed: {stderr}");
    assert!(
        after_flush.contains("[jit] install"),
        "traces install while a parked thread holds the old generation"
    );
}
