//! GC and tracing regressions for async execution. For exits of traces that sink an
//! `async for` step's awaitable (docs/contracts/jit.md §10.4),
//! each exit makes the awaitable once and the interpreter steps it, so none is dropped
//! unstepped and nothing is printed about a coroutine method never awaited.

use std::process::Command;

/// A sieve of async generators, each over the previous one, driven without an event loop:
/// its loop trace inlines several levels and leaves through fast exit blocks that
/// materialise the loop frame's sunk `async_generator_asend` awaitable and write the
/// generators' images back, across collections that arm those generators' write barriers.
const SOURCE: &str = "\
import sys

async def generate():
    i = 2
    while True:
        yield i
        i += 1

async def sift(ch, prime):
    async for i in ch:
        if i % prime != 0:
            yield i

async def primes(n):
    ch = generate()
    total = 0
    for _ in range(n):
        prime = await ch.__anext__()
        total += prime
        ch = sift(ch, prime)
    return total

def run(n):
    try:
        primes(n).send(None)
    except StopIteration as stop:
        return stop.value

sys.setrecursionlimit(5000)
print(run(300), run(500))
";

/// Standard output and standard error of `x2 FLAGS script`.
fn run(flags: &[&str], script: &std::path::Path) -> (String, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_x2"))
        .args(flags)
        .arg(script)
        .env("PYTHONHASHSEED", "0")
        // The trace must stay for its exits to be taken: with this knob its runs always look
        // cheaper than the interpreter's, whatever its unsink calls are charged
        // (`Engine::note_run`).
        .env("X2_JIT_IR_PICOS", "1000000")
        .output()
        .expect("run x2");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(output.status.success(), "x2 {flags:?} failed: {stderr}");
    (String::from_utf8_lossy(&output.stdout).into_owned(), stderr)
}

#[test]
fn collection_preserves_context_across_native_calls_and_task_steps() {
    let path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/asyncio_context_gc.py");
    for jit in ["--jit=off", "--jit=on"] {
        let (stdout, stderr) = run(&[jit, "--baseline=off"], &path);
        assert_eq!(stdout, "contexts restored\n");
        assert_eq!(stderr, "");
    }
}

#[test]
fn an_exit_makes_its_sunk_awaitable_once() {
    let path = std::env::temp_dir().join(format!("x2_jit_async_exits_{}.py", std::process::id()));
    std::fs::write(&path, SOURCE).expect("write the program");
    let results = [
        run(&["--jit=off", "--baseline=off"], &path),
        run(&["--jit=on", "--baseline=off"], &path),
        run(&["--jit=on", "--baseline=on"], &path),
    ];
    let _ = std::fs::remove_file(&path);
    for (stdout, stderr) in results {
        assert_eq!(stdout, "271061 824693\n");
        assert_eq!(stderr, "", "nothing is warned about");
    }
}
