//! Script-side JIT, IR, bytecode and instruction-counter contracts in Python and JavaScript.

mod support;

use std::path::Path;
use std::process::Command;

const SCRIPTS: [&str; 2] = ["probe.py", "probe.js"];
const TRACE: &[&str] = &["--jit=on", "--baseline=off", "--jit-hotloop=50"];
const OFF: &[&str] = &["--jit=off", "--baseline=off"];

fn run(script: &str, flags: &[&str], args: &[&str]) -> (String, String) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data/jit_introspect")
        .join(script);
    let output = Command::new(support::x2())
        .args(flags)
        .arg(path)
        .args(args)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .env("PYTHONHASHSEED", "0")
        .output()
        .expect("run x2");
    let stdout = String::from_utf8(output.stdout).expect("UTF-8 stdout");
    let stderr = String::from_utf8(output.stderr).expect("UTF-8 stderr");
    assert!(
        output.status.success() && stdout.lines().last() == Some("ok"),
        "{script} {flags:?} {} ({})\nstdout:\n{stdout}\nstderr:\n{stderr}",
        args[0],
        output.status,
    );
    (stdout, stderr)
}

fn marked<'a>(text: &'a str, begin: &str, end: &str) -> &'a str {
    text.split_once(begin)
        .and_then(|(_, after)| after.split_once(end))
        .map(|(inside, _)| inside)
        .unwrap_or_else(|| panic!("missing {begin:?} / {end:?} in {text}"))
}

#[test]
fn handles_events_and_listing_match_same_run_dumps() {
    let mut flags = TRACE.to_vec();
    flags.push("--jit-dump=trace,asm");
    for script in SCRIPTS {
        let (stdout, stderr) = run(script, &flags, &["trace"]);
        let events: Vec<_> = stdout
            .lines()
            .filter_map(|line| line.strip_prefix("@@event "))
            .collect();
        let logged: Vec<_> = marked(&stderr, "@@begin\n", "@@end\n")
            .lines()
            .filter_map(|line| line.strip_prefix("[jit] "))
            .collect();
        assert_eq!(events, logged, "{script}: event text and order");
        let install = stdout
            .lines()
            .find_map(|line| line.strip_prefix("@@install "))
            .expect("install described by trace handle");
        assert!(logged.contains(&install), "{script}: {install:?} not in {logged:?}");

        let rendered = marked(&stdout, "@@render\n", "@@end-render\n");
        let header = rendered.lines().next().expect("nonempty render()");
        assert!(header.starts_with("=== trace "), "{script}: {header}");
        let dump = stdout.split_once("@@render\n").expect("render marker").0;
        let at = dump.find(header).expect("CLI dump contains the trace header");
        let after_header = at + header.len();
        let end = dump[after_header..]
            .find("\n=== ")
            .or_else(|| dump[after_header..].find("\n@@"))
            .map_or(dump.len(), |offset| after_header + offset + 1);
        assert_eq!(rendered, &dump[at..end], "{script}: render() listing");
    }
}

#[test]
fn capture_options_and_ir_reinstall() {
    for script in SCRIPTS {
        run(script, TRACE, &["ir"]);
    }
}

#[test]
fn no_engine_errors() {
    for script in SCRIPTS {
        run(script, OFF, &["off"]);
    }
}

#[test]
fn measure_empty_loop_by_tier() {
    for script in SCRIPTS {
        let measure = |flags, tier| {
            let (stdout, _) = run(script, flags, &["measure", tier]);
            let value = stdout
                .lines()
                .find_map(|line| line.strip_prefix("@@measure "))
                .expect("measure result");
            if value == "unsupported" {
                None
            } else {
                let value = value.parse::<f64>().expect("instructions per iteration");
                assert!(value.is_finite() && value > 0.0, "{script} {tier}: {value}");
                Some(value)
            }
        };
        let interp = measure(OFF, "interp");
        let base = measure(&["--jit=off", "--baseline=on"], "baseline");
        let trace = measure(TRACE, "trace");
        match (interp, base, trace) {
            (Some(interp), Some(_), Some(trace)) => {
                assert!(interp > trace, "{script}: interpreter {interp}, trace {trace}");
            }
            (None, None, None) => (),
            _ => panic!("{script}: instruction counter availability differs by tier"),
        }
    }
}

#[test]
fn assemble_stdlib_and_patch_instruction() {
    run("probe.py", OFF, &["bytecode"]);

    let module = ts::compile_module(
        "function change(a, b) { return a + b; }",
        "change.js",
        &ts::JsxOptions::default(),
    )
    .expect("compile a JavaScript addition");
    let function = module
        .children
        .iter()
        .find(|unit| unit.name.as_ref() == "change")
        .expect("addition function");
    let listing = compiler::disassemble(function);
    run("probe.js", OFF, &["bytecode", &listing]);
}
