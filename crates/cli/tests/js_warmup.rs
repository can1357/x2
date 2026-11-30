//! A JavaScript main warms up with the same hot thresholds however it runs: as `x2 FILE`, or
//! through `_x2.run_js_main` inside a Python process (the micro benchmark worker), which used
//! to keep Python's (docs/contracts/jit.md §10, `VmConfig::warm_up_for`).

use std::process::Command;

/// Prints the loop threshold counters are armed with.
const PROGRAM: &str = "console.log(require('x2:jit').opt().hotloop);\n";

/// Imports `warm.js` from the directory `argv[1]` (under Python's thresholds), then runs it
/// as a main the way `corpus/tools/micro_worker_child.py` does.
const RUNNER: &str = "\
import importlib.machinery, sys
from _x2 import run_js_main
spec = importlib.machinery.PathFinder.find_spec('warm', [sys.argv[1]])
module = type(sys)('warm')
spec.loader.exec_module(module)
main = type(sys)('__main__')
main.__file__ = spec.origin
main.__builtins__ = module.__builtins__
run_js_main(spec.loader.get_code('warm'), main.__dict__)
";

fn run(args: &[&str]) -> String {
    let dir = std::env::temp_dir().join(format!("x2_js_warmup_{}_{}", std::process::id(), args.len()));
    std::fs::create_dir_all(&dir).expect("create the directory");
    std::fs::write(dir.join("warm.js"), PROGRAM).expect("write the program");
    let runner = dir.join("runner.py");
    std::fs::write(&runner, RUNNER).expect("write the runner");
    let standalone = Command::new(env!("CARGO_BIN_EXE_x2"))
        .args(args)
        .arg(dir.join("warm.js"))
        .output()
        .expect("run x2");
    let embedded = Command::new(env!("CARGO_BIN_EXE_x2"))
        .args(args)
        .arg(&runner)
        .arg(&dir)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("run x2");
    let _ = std::fs::remove_dir_all(&dir);
    for output in [&standalone, &embedded] {
        assert!(output.status.success(), "x2 failed: {}", String::from_utf8_lossy(&output.stderr));
    }
    format!(
        "{}{}",
        String::from_utf8_lossy(&standalone.stdout),
        String::from_utf8_lossy(&embedded.stdout)
    )
}

#[test]
fn a_javascript_main_run_from_python_warms_up_as_it_does_alone() {
    // Alone; then imported by Python (Python's threshold) and run as a main (JavaScript's).
    assert_eq!(run(&["--jit=on", "--baseline=on"]), "1024\n56\n1024\n");
    // An explicit threshold holds everywhere.
    assert_eq!(run(&["--jit=on", "--baseline=on", "--jit-hotloop=56"]), "56\n56\n56\n");
}
