//! Script-side JIT, IR, bytecode and performance-counter contracts in Python and JavaScript.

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
fn counter_reports_and_measurement_warmup() {
    const KEYS: &str = concat!(
        "instructions cycles user_ns system_ns branches branch_misses cache_references cache_misses ",
        "page_faults context_switches page_ins package_idle_wakeups interrupt_wakeups ",
        "disk_read_bytes disk_write_bytes qos_default_ns qos_maintenance_ns qos_background_ns ",
        "qos_utility_ns qos_legacy_ns qos_user_initiated_ns qos_user_interactive_ns billed_system_ns ",
        "serviced_system_ns logical_write_bytes peak_physical_footprint_bytes billed_energy ",
        "serviced_energy runnable_ns performance_user_ns performance_system_ns performance_instructions ",
        "performance_cycles energy_nj performance_energy_nj secure_system_ns performance_secure_system_ns ",
        "peak_neural_footprint_bytes page_wait_ns page_cache_hits thread_cycles thread_user_ns thread_system_ns ",
        "peak_resident_bytes peak_commit_bytes peak_paged_pool_bytes peak_nonpaged_pool_bytes",
    );
    let scope = if cfg!(target_os = "linux") {
        "thread"
    } else if cfg!(any(target_os = "macos", windows)) {
        "task"
    } else {
        "none"
    };
    for script in SCRIPTS {
        run(script, OFF, &["counters", KEYS, scope]);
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
fn compiled_callbacks_and_await_continuations_keep_their_frames() {
    // With traces on, word 0 keeps counting toward an entry trace; without them a loop trip
    // compiles a function whose entry was never anchored.
    run(
        "host-entry.js",
        &["--jit=on", "--baseline=on", "--baseline-hotfunc=8", "--hot-func=60000", "--jit-hotloop=60000"],
        &["traced"],
    );
    run(
        "host-entry.js",
        &["--jit=off", "--baseline=on", "--baseline-hotfunc=8", "--hot-loop=8"],
        &["floor"],
    );
}

#[test]
fn assemble_and_patch_javascript_instruction() {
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
