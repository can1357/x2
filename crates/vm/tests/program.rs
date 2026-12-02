//! The script name `x2 FILE.py` runs under, against CPython 3.15.2 (run in
//! `/private/tmp/probe`, reached from a shell in `/tmp/probe`):
//!
//! ```text
//! python3 sub/s.py             __file__ == '/private/tmp/probe/sub/s.py'
//! python3 ./sub/../sub/s.py    __file__ == '/private/tmp/probe/./sub/../sub/s.py'
//! python3 /tmp/probe/sub/s.py  __file__ == '/tmp/probe/sub/s.py'
//! python3 /private/tmp/probe/sub//s.py  __file__ unchanged
//! ```

mod support;

use std::env;
use std::panic;
use std::sync::atomic::{AtomicUsize, Ordering};

use abi::Value;
use objects::string;
use support::{config, int, start_vm as start, text};
use vm::program::{
    CliError, Command, Flags, Invocation, Target, help_text, main_path, parse_command_line,
    run_file, trailing_argv, usage_text, version_text,
};
use vm::state::{JitPerf, VTUNE_COLLECTOR};
use vm::{Driver, StateKey, VmThread};

#[test]
fn absolute_paths_stay_as_given() {
    assert_eq!(main_path("/tmp/probe/sub/s.py"), "/tmp/probe/sub/s.py");
    assert_eq!(
        main_path("/private/tmp/probe/sub//s.py"),
        "/private/tmp/probe/sub//s.py"
    );
}

#[test]
fn relative_paths_join_the_current_directory_unnormalised() {
    let cwd = env::current_dir().expect("current directory");
    assert_eq!(
        main_path("./sub/../sub/s.py"),
        format!("{}/./sub/../sub/s.py", cwd.display())
    );
    assert_eq!(main_path("s.py"), format!("{}/s.py", cwd.display()));
}

#[test]
fn an_unreadable_script_exits_with_status_2() {
    let mut vm = start(config(Driver::Match, false, false));
    assert_eq!(run_file(&mut vm, "no/such/x2_script.py"), 2);
}

static ORDER: StateKey = StateKey::new("test.order");
static KEPT: StateKey = StateKey::new("test.kept");

/// Appends `digit` to the decimal number kept under [`ORDER`].
fn record(vm: &mut VmThread, digit: i64) {
    let before = vm.state(&ORDER);
    let value = if before.is_unbound() {
        0
    } else {
        before.as_int()
    };
    vm.set_state(&ORDER, int(value * 10 + digit));
}

fn first(vm: &mut VmThread) {
    record(vm, 1);
}

fn second(vm: &mut VmThread) {
    assert!(!vm.is_finalizing(), "exit hooks run before finalization");
    record(vm, 2);
}

fn reregisters(vm: &mut VmThread) {
    record(vm, 3);
    vm.at_exit(first);
}

#[test]
fn exit_hooks_run_last_first_and_once_on_every_exit_path() {
    let mut vm = start(config(Driver::Match, false, true));
    assert!(vm.state(&ORDER).is_unbound());
    vm.at_exit(first);
    vm.at_exit(second);
    vm.at_exit(reregisters);
    assert!(!vm.is_finalizing());
    assert_eq!(run_file(&mut vm, "no/such/x2_script.py"), 2);
    assert_eq!(vm.state(&ORDER), int(3121));
    assert!(vm.is_finalizing());
    assert_eq!(run_file(&mut vm, "no/such/x2_script.py"), 2);
    assert_eq!(vm.state(&ORDER), int(3121));
}

#[test]
fn native_state_is_per_thread_and_rooted() {
    let mut vm = start(config(Driver::Match, false, true));
    let other = start(config(Driver::Match, false, false));
    let kept = string::from_str(&mut vm.rt, "kept across collections").expect("str");
    vm.set_state(&KEPT, kept);
    vm.rt.collect();
    assert_eq!(text(vm.state(&KEPT)), "kept across collections");
    assert!(other.state(&KEPT).is_unbound());
    vm.set_state(&KEPT, Value::UNBOUND);
    assert!(vm.state(&KEPT).is_unbound());
    assert_eq!(KEPT.name(), "test.kept");
}

static DROP_EXIT_RUNS: AtomicUsize = AtomicUsize::new(0);
static DROP_TEARDOWN_ORDER: AtomicUsize = AtomicUsize::new(0);

fn count_exit(_vm: &mut VmThread) {
    DROP_EXIT_RUNS.fetch_add(1, Ordering::SeqCst);
}

/// Records that it ran after the exit hook (`10 + runs so far`).
fn record_teardown(_vm: &mut VmThread) {
    let exits = DROP_EXIT_RUNS.load(Ordering::SeqCst);
    DROP_TEARDOWN_ORDER.store(10 + exits, Ordering::SeqCst);
}

#[test]
fn dropping_a_thread_runs_its_remaining_hooks() {
    let mut vm = start(config(Driver::Match, false, true));
    vm.at_teardown(record_teardown);
    vm.at_exit(count_exit);
    drop(vm);
    assert_eq!(DROP_EXIT_RUNS.load(Ordering::SeqCst), 1);
    assert_eq!(DROP_TEARDOWN_ORDER.load(Ordering::SeqCst), 11);

    let mut vm = start(config(Driver::Match, false, false));
    vm.at_exit(count_exit);
    assert_eq!(run_file(&mut vm, "no/such/x2_script.py"), 2);
    drop(vm);
    assert_eq!(
        DROP_EXIT_RUNS.load(Ordering::SeqCst),
        2,
        "exit hooks run at most once"
    );
}

static PANIC_EXIT_RUNS: AtomicUsize = AtomicUsize::new(0);
static PANIC_TEARDOWN_RUNS: AtomicUsize = AtomicUsize::new(0);

fn panic_exit(_vm: &mut VmThread) {
    PANIC_EXIT_RUNS.fetch_add(1, Ordering::SeqCst);
}

fn panic_teardown(_vm: &mut VmThread) {
    PANIC_TEARDOWN_RUNS.fetch_add(1, Ordering::SeqCst);
}

#[test]
fn a_panic_runs_only_the_teardown_hooks() {
    let outcome = panic::catch_unwind(|| {
        let mut vm = start(config(Driver::Match, false, false));
        vm.at_exit(panic_exit);
        vm.at_teardown(panic_teardown);
        panic!("unwinding through a live interpreter thread");
    });
    assert!(outcome.is_err());
    assert_eq!(PANIC_EXIT_RUNS.load(Ordering::SeqCst), 0);
    assert_eq!(PANIC_TEARDOWN_RUNS.load(Ordering::SeqCst), 1);
}

// Command-line parsing (`vm::program::parse_command_line`), expectations probed on CPython
// 3.15.2 (`python3.15 -c 'import sys; print(sys.argv, sys.path[0], sys.flags, ...)'`).

fn args(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| (*item).to_owned()).collect()
}

const fn no_environment(_name: &str) -> Option<String> {
    None
}

fn invocation(items: &[&str], env: &dyn Fn(&str) -> Option<String>) -> Invocation {
    match parse_command_line(&args(items), env) {
        Ok(Command::Run(invocation)) => *invocation,
        other => panic!("expected a run for {items:?}, got {other:?}"),
    }
}

#[test]
fn vtune_collector_defaults_the_profiler_hooks_to_vtune() {
    let collector =
        |path: &'static str| move |name: &str| (name == VTUNE_COLLECTOR).then(|| path.to_owned());
    let hooks = |items: &[&str], env: &dyn Fn(&str) -> Option<String>| {
        invocation(items, env).config.jit_perf
    };
    let vtune = collector("/opt/intel/oneapi/vtune/latest/lib64/runtime/libittnotify_collector.so");
    assert_eq!(hooks(&["-c", "pass"], &no_environment), JitPerf::Off);
    assert_eq!(hooks(&["-c", "pass"], &collector("")), JitPerf::Off);
    assert_eq!(hooks(&["-c", "pass"], &vtune), JitPerf::Vtune);
    assert_eq!(hooks(&["-E", "-c", "pass"], &vtune), JitPerf::Vtune);
    assert_eq!(
        hooks(&["--jit-perf=map", "-c", "pass"], &vtune),
        JitPerf::Map
    );
    assert_eq!(
        hooks(&["--jit-perf", "-c", "pass"], &vtune),
        JitPerf::Jitdump
    );
    assert_eq!(
        hooks(&["--jit-perf=vtune", "-c", "pass"], &no_environment),
        JitPerf::Vtune
    );
}

#[test]
fn cpu_count_configuration() {
    fn env(value: &str) -> impl Fn(&str) -> Option<String> {
        move |key| (key == "PYTHON_CPU_COUNT").then(|| value.to_owned())
    }
    let from_env = invocation(&[], &env("3"));
    assert_eq!(from_env.cpu_count, 3);
    assert!(from_env.xoptions.is_empty());

    let from_cli = invocation(&["-X", "cpu_count=5"], &env("7"));
    assert_eq!(from_cli.cpu_count, 5);
    assert_eq!(
        from_cli.xoptions,
        vec![("cpu_count".to_owned(), Some("5".to_owned()))]
    );

    let repeated = invocation(&["-Xcpu_count=3", "-X", "cpu_count=5"], &no_environment);
    assert_eq!(repeated.cpu_count, 3);
    assert_eq!(repeated.xoptions, from_cli.xoptions);

    for value in ["", "default"] {
        assert_eq!(invocation(&[], &env(value)).cpu_count, -1);
    }
    assert_eq!(
        invocation(&["-X", "cpu_count=default"], &env("7")).cpu_count,
        -1
    );
    for option in ["-E", "-I"] {
        assert_eq!(invocation(&[option], &env("x")).cpu_count, -1);
    }
    assert_eq!(
        invocation(&["-X", "cpu_count= +2147483647"], &no_environment).cpu_count,
        i32::MAX
    );
}

#[test]
fn cpu_count_invalid_configuration() {
    const FATAL: &str = "Fatal Python error: config_init_cpu_count: \
        -X cpu_count=n option: n is missing or an invalid number, n must be greater than 0\n\
        Python runtime state: preinitialized\n\n";
    for option in [
        "cpu_count=0",
        "cpu_count=abc",
        "cpu_count=",
        "cpu_count=-2",
        "cpu_count",
        "cpu_count=2147483648",
        "cpu_count=5 ",
    ] {
        assert!(
            matches!(
                parse_command_line(&args(&["-X", option]), &no_environment),
                Err(CliError::Fatal(text)) if text == FATAL
            ),
            "{option}"
        );
    }
    for value in ["x", "0", "-1"] {
        let env = |name: &str| (name == "PYTHON_CPU_COUNT").then(|| value.to_owned());
        // CPython validates the environment, even if -X would override a valid value.
        for items in [&[][..], &["-X", "cpu_count=5"][..]] {
            assert!(
                matches!(
                    parse_command_line(&args(items), &env),
                    Err(CliError::Fatal(text)) if text == FATAL
                ),
                "{value}, {items:?}"
            );
        }
    }
}

/// The `sys.path` entries after `PYTHONPATH`: `python315.zip` beside the standard library,
/// the standard library, x2's extension directory when there is one, then the standard
/// library's `lib-dynload` (ADR 0082).
fn library() -> Vec<String> {
    let stdlib = vm::import::default_stdlib_path();
    let zip = stdlib
        .parent()
        .expect("the standard library has a parent")
        .join("python315.zip");
    [zip, stdlib.to_path_buf()]
        .into_iter()
        .chain(vm::program::dynload_directory())
        .chain([stdlib.join("lib-dynload")])
        .map(|path| path.to_string_lossy().into_owned())
        .collect()
}

#[test]
fn clustered_options_warnings_and_script_arguments() {
    let run = invocation(
        &[
            "-uq",
            "-OO",
            "-b",
            "-Wignore",
            "-W",
            "error",
            "-Wignore",
            "-B",
            "script.py",
            "-bb",
            "-Werror",
        ],
        &no_environment,
    );
    assert_eq!(run.target, Target::Script("script.py".to_owned()));
    assert_eq!(run.argv, ["script.py", "-bb", "-Werror"]);
    assert_eq!(run.bytes_warning, 1);
    // CPython keeps the first occurrence: `-Werror -Wignore -Werror` → ['error', 'ignore'].
    assert_eq!(run.warnoptions, ["ignore", "error"]);
    assert_eq!(
        run.flags,
        Flags {
            optimize: 2,
            unbuffered: true,
            quiet: true,
            dont_write_bytecode: true,
            ..Flags::default()
        }
    );
    let doubled = invocation(&["-bb", "--", "-script.py"], &no_environment);
    assert_eq!(doubled.bytes_warning, 2);
    assert_eq!(doubled.target, Target::Script("-script.py".to_owned()));
    assert_eq!(doubled.argv, ["-script.py"]);
}

#[test]
fn command_module_and_stdin_targets_and_their_argv() {
    let command = invocation(&["-c", "print(1)", "-x", "a"], &no_environment);
    assert_eq!(command.target, Target::Command("print(1)".to_owned()));
    assert_eq!(command.argv, ["-c", "-x", "a"]);
    assert_eq!(command.path0.as_deref(), Some(""));
    assert_eq!(command.path, library());
    let attached = invocation(&["-Ecprint(2)"], &no_environment);
    assert_eq!(attached.target, Target::Command("print(2)".to_owned()));
    assert!(attached.flags.ignore_environment);
    let module = invocation(&["-mjson.tool", "in.json"], &no_environment);
    assert_eq!(module.target, Target::Module("json.tool".to_owned()));
    assert_eq!(module.argv, ["-m", "in.json"]);
    let cwd = env::current_dir().expect("cwd").display().to_string();
    assert_eq!(module.path0.as_deref(), Some(cwd.as_str()));
    for (items, argv) in [
        (&[][..], &[""][..]),
        (&["-"][..], &["-"][..]),
        (&["-", "a"][..], &["-", "a"][..]),
        (&["--", "-"][..], &["-"][..]),
    ] {
        let run = invocation(items, &no_environment);
        assert_eq!(run.target, Target::Stdin);
        assert_eq!(run.argv, argv);
        assert_eq!(run.path0.as_deref(), Some(""));
    }
}

#[test]
fn usage_errors_and_version_and_help() {
    for (items, message) in [
        (&["-Z"][..], "Unknown option: -Z"),
        (&["--foo"][..], "Unknown option: --foo"),
        (&["-c"][..], "Argument expected for the -c option"),
        (&["-m"][..], "Argument expected for the -m option"),
        (&["-W"][..], "Argument expected for the -W option"),
        (&["-X"][..], "Argument expected for the -X option"),
    ] {
        match parse_command_line(&args(items), &no_environment) {
            Err(CliError::Usage(text)) => assert_eq!(text, message),
            other => panic!("expected a usage error for {items:?}, got {other:?}"),
        }
    }
    assert_eq!(
        usage_text("python3.15"),
        "usage: python3.15 [option] ... [-c cmd | -m mod | file | -] [arg] ...\nTry `python -h' for more information.\n"
    );
    assert!(matches!(
        parse_command_line(&args(&["-V"]), &no_environment),
        Ok(Command::Version(1))
    ));
    assert!(matches!(
        parse_command_line(&args(&["-VV", "x.py"]), &no_environment),
        Ok(Command::Version(2))
    ));
    assert!(matches!(
        parse_command_line(&args(&["--version"]), &no_environment),
        Ok(Command::Version(1))
    ));
    assert_eq!(version_text(1), "Python 3.15.2\n");
    assert!(version_text(2).starts_with("Python 3.15.2 "));
    for help in ["-h", "-?", "--help"] {
        assert!(matches!(
            parse_command_line(&args(&[help, "-Z"]), &no_environment),
            Ok(Command::Help)
        ));
    }
    assert!(help_text("x2").starts_with("usage: x2 [option] ..."));
}

#[test]
fn environment_variables_and_isolation() {
    let environment = |name: &str| {
        match name {
            "PYTHONWARNINGS" => Some("error,,ignore::DeprecationWarning"),
            "PYTHONOPTIMIZE" => Some("x"),
            "PYTHONUNBUFFERED" => Some("0"),
            "PYTHONDONTWRITEBYTECODE" => Some("1"),
            "PYTHONHASHSEED" => Some("123"),
            "PYTHONPATH" => Some("/x2/a::/x2/a/../a"),
            "PYTHONSAFEPATH" => Some(""),
            _ => None,
        }
        .map(str::to_owned)
    };
    let run = invocation(&["-X", "dev", "-W", "error", "-c", "pass"], &environment);
    assert_eq!(
        run.warnoptions,
        ["default", "error", "ignore::DeprecationWarning"]
    );
    assert_eq!(run.flags.optimize, 1);
    assert!(
        !run.flags.unbuffered,
        "PYTHONUNBUFFERED=0 leaves buffering on"
    );
    assert!(run.flags.dont_write_bytecode);
    assert!(run.flags.dev_mode);
    assert!(!run.flags.safe_path, "an empty value is unset");
    assert_eq!(run.config.hash_seed, Some(123));
    let cwd = env::current_dir().expect("cwd").display().to_string();
    // CPython's getpath makes `PYTHONPATH` entries absolute; `site` drops duplicates later.
    let mut expected = vec!["/x2/a".to_owned(), cwd, "/x2/a".to_owned()];
    expected.extend(library());
    assert_eq!(run.path, expected);
    assert_eq!(run.path0.as_deref(), Some(""));
    assert_eq!(run.xoptions, [("dev".to_owned(), None)]);

    let ignored = invocation(&["-E", "-c", "pass"], &environment);
    assert_eq!(ignored.warnoptions, Vec::<String>::new());
    assert_eq!(ignored.config.hash_seed, None);
    assert_eq!(ignored.flags.optimize, 0);
    assert_eq!(ignored.path, library());

    let isolated = invocation(&["-I", "-c", "pass"], &environment);
    assert!(isolated.flags.isolated && isolated.flags.ignore_environment);
    assert!(isolated.flags.safe_path && isolated.flags.no_user_site);
    assert_eq!(isolated.path, library());
    assert_eq!(isolated.path0, None);
}

#[test]
fn invalid_configuration_values_are_fatal_errors() {
    let seed = |name: &str| (name == "PYTHONHASHSEED").then(|| "abc".to_owned());
    match parse_command_line(&args(&["-c", "pass"]), &seed) {
        Err(CliError::Fatal(text)) => assert_eq!(
            text,
            "Fatal Python error: config_init_hash_seed: PYTHONHASHSEED must be \"random\" or an integer in range [0; 4294967295]\nPython runtime state: preinitialized\n\n"
        ),
        other => panic!("expected a fatal error, got {other:?}"),
    }
    let random = |name: &str| (name == "PYTHONHASHSEED").then(|| "random".to_owned());
    assert_eq!(invocation(&["-c", "pass"], &random).config.hash_seed, None);
    match parse_command_line(&args(&["-X", "utf8=2", "-c", "pass"]), &no_environment) {
        Err(CliError::Fatal(text)) => assert_eq!(
            text,
            "Fatal Python error: preconfig_init_utf8_mode: invalid -X utf8 option value\nPython runtime state: preinitializing\n\n"
        ),
        other => panic!("expected a fatal error, got {other:?}"),
    }
    match parse_command_line(
        &args(&["-X", "int_max_str_digits=5", "-c", "pass"]),
        &no_environment,
    ) {
        Err(CliError::Fatal(text)) => {
            assert!(text.contains(
                "-X int_max_str_digits: invalid limit; must be >= 640 or 0 for unlimited."
            ));
        }
        other => panic!("expected a fatal error, got {other:?}"),
    }
    let digits = invocation(
        &[
            "-X",
            "int_max_str_digits=1000",
            "-X",
            "utf8",
            "-Xa=b=c",
            "-c",
            "pass",
        ],
        &no_environment,
    );
    assert_eq!(digits.int_max_str_digits, Some(1000));
    assert!(digits.flags.utf8_mode);
    assert_eq!(
        digits.xoptions,
        [
            ("int_max_str_digits".to_owned(), Some("1000".to_owned())),
            ("utf8".to_owned(), None),
            ("a".to_owned(), Some("b=c".to_owned())),
        ]
    );
}

/// `-X gil` and `PYTHON_GIL` as in CPython 3.15.2's default (GIL) build: `1` is accepted, `0`
/// and anything else are fatal; an empty `PYTHON_GIL` is unset and `-E` ignores it; the
/// variable is checked before `-X gil`, after `PYTHONHASHSEED` and `-X utf8`, before
/// `-X frozen_modules` and `-X int_max_str_digits`.
#[test]
fn gil_options_follow_the_default_build() {
    const DISABLE: &str = concat!(
        "Fatal Python error: config_read_gil: Disabling the GIL is not supported by this build\n",
        "Python runtime state: preinitialized\n\n",
    );
    const INVALID: &str = concat!(
        "Fatal Python error: config_read_gil: PYTHON_GIL / -X gil must be \"0\" or \"1\"\n",
        "Python runtime state: preinitialized\n\n",
    );
    let enabled = ["-X", "gil=1", "-c", "pass"];
    let accepted = invocation(&enabled, &|name| gil_variable(name, "1"));
    assert_eq!(
        accepted.xoptions,
        [("gil".to_owned(), Some("1".to_owned()))]
    );
    invocation(&["-c", "pass"], &|name| gil_variable(name, ""));
    invocation(&["-E", "-c", "pass"], &|name| gil_variable(name, "0"));
    invocation(&["-I", "-c", "pass"], &|name| gil_variable(name, "2"));
    assert_eq!(fatal_error(&["-X", "gil=0"], ""), DISABLE);
    assert_eq!(fatal_error(&[], "0"), DISABLE);
    for option in ["gil=2", "gil=01", "gil=", "gil=on", "gil"] {
        assert_eq!(fatal_error(&["-X", option], ""), INVALID);
    }
    for value in ["2", "01", "on"] {
        assert_eq!(fatal_error(&[], value), INVALID);
    }
    assert_eq!(fatal_error(&["-X", "gil=1"], "0"), DISABLE);
    assert_eq!(fatal_error(&["-X", "gil=0"], "1"), DISABLE);
    let utf8 = fatal_error(&["-X", "utf8=x"], "0");
    assert!(utf8.contains("preconfig_init_utf8_mode"), "{utf8}");
    let later = [
        "frozen_modules=x",
        "int_max_str_digits=x",
        "tracemalloc=x",
        "lazy_imports=x",
    ];
    for option in later {
        assert_eq!(fatal_error(&["-X", "gil=0", "-X", option], ""), DISABLE);
    }
    let seed_and_gil = |name: &str| match name {
        "PYTHONHASHSEED" => Some("x".to_owned()),
        "PYTHON_GIL" => Some("0".to_owned()),
        _ => None,
    };
    match parse_command_line(&args(&["-c", "pass"]), &seed_and_gil) {
        Err(CliError::Fatal(text)) => assert!(text.contains("config_init_hash_seed"), "{text}"),
        other => panic!("expected a fatal error, got {other:?}"),
    }
}

/// `PYTHON_GIL` set to `value` (`""` is unset, as CPython reads an empty variable).
fn gil_variable(name: &str, value: &str) -> Option<String> {
    (name == "PYTHON_GIL").then(|| value.to_owned())
}

/// The fatal error text of `x2 OPTIONS -c pass` with `PYTHON_GIL=gil`.
fn fatal_error(options: &[&str], gil: &str) -> String {
    let mut items = options.to_vec();
    items.extend(["-c", "pass"]);
    match parse_command_line(&args(&items), &|name| gil_variable(name, gil)) {
        Err(CliError::Fatal(text)) => text,
        other => panic!("expected a fatal error for {items:?}, got {other:?}"),
    }
}

#[test]
fn x2_options_set_the_thread_configuration() {
    let run = invocation(
        &[
            "--driver=match",
            "--gc-stress",
            "--deopt-stress",
            "--deopt-seed=0x10",
            "--cache-stats",
            "s.py",
        ],
        &no_environment,
    );
    assert_eq!(run.config.driver, Driver::Match);
    assert!(run.config.gc_stress && run.config.cache_stats);
    assert_eq!(run.config.deopt_seed, 16);
    assert!(matches!(
        parse_command_line(&args(&["--deopt-seed=zz", "s.py"]), &no_environment),
        Err(CliError::Usage(_))
    ));
}

#[test]
fn the_jit_and_the_baseline_tier_are_on_by_default() {
    let tiers = vm::program::TIERS_BY_DEFAULT;
    let defaults = invocation(&["s.py"], &no_environment).config;
    assert_eq!(defaults.jit, tiers);
    let on = if tiers {
        vm::state::Baseline::On
    } else {
        vm::state::Baseline::Off
    };
    assert_eq!(defaults.baseline, on);
    let off = invocation(&["--jit=off", "--baseline=off", "s.py"], &no_environment).config;
    assert!(!off.jit);
    assert_eq!(off.baseline, vm::state::Baseline::Off);
    let recording = invocation(&["--jit=on", "--record", "s.py"], &no_environment).config;
    assert!(!recording.jit && !recording.jit_stress);
}

#[test]
fn tiered_js_warmup_preserves_explicit_thresholds() {
    if !vm::program::TIERS_BY_DEFAULT {
        return;
    }
    for args in [&["s.ts"][..], &["run", "s.js"], &["-e", "1"]] {
        let config = invocation(args, &no_environment).config;
        assert_eq!((config.jit_hotloop, config.hot_func, config.baseline_hotfunc), (1024, 12000, Some(512)));
    }
    let config = invocation(
        &["--jit-hotloop=56", "--hot-func=3000", "--baseline-hotfunc=100", "s.ts"],
        &no_environment,
    ).config;
    assert_eq!((config.jit_hotloop, config.hot_func, config.baseline_hotfunc), (56, 3000, Some(100)));
}

#[test]
fn bun_options_never_supply_the_target_or_arguments() {
    for options in ["--preload=/tmp/nope.js", "--preload /tmp/nope.js", "-r ./hook.cjs --no-addons", "--smol"] {
        let env = |name: &str| (name == "BUN_OPTIONS").then(|| options.to_owned());
        let python = invocation(&["-c", "print(1)"], &env);
        assert_eq!(python.target, Target::Command("print(1)".to_owned()), "{options}");
        assert_eq!(trailing_argv(&python), 0, "{options}");
        let script = invocation(&["argv.js", "a", "b"], &env);
        assert_eq!(script.target, Target::Script("argv.js".to_owned()), "{options}");
        assert_eq!((script.argv.as_slice(), trailing_argv(&script)), (args(&["argv.js", "a", "b"]).as_slice(), 3), "{options}");
        assert_eq!(script.no_addons, options.contains("--no-addons"), "{options}");
        let test = invocation(&["test", "x.test.ts"], &env);
        assert_eq!(test.argv, args(&["-c", "x.test.ts"]), "{options}");
        assert!(matches!(parse_command_line(&args(&["--help"]), &env), Ok(Command::Help)), "{options}");
    }
}

#[test]
fn baseline_options_set_the_thread_configuration() {
    let run = invocation(
        &[
            "--baseline=always",
            "--baseline-stress",
            "--baseline-hotfunc=7",
            "--baseline-maxmcode=2",
            "s.py",
        ],
        &no_environment,
    );
    assert_eq!(run.config.baseline, vm::state::Baseline::Always);
    assert!(run.config.baseline_stress);
    assert_eq!(run.config.baseline_hotfunc, Some(7));
    assert_eq!(run.config.baseline_maxmcode, 2 << 20);
    assert_eq!(
        invocation(
            &["--baseline=on", "--baseline=off", "s.py"],
            &no_environment
        )
        .config
        .baseline,
        vm::state::Baseline::Off
    );
    for bad in [
        "--baseline=maybe",
        "--baseline-hotfunc=0",
        "--baseline-maxmcode=129",
    ] {
        assert!(matches!(
            parse_command_line(&args(&[bad, "s.py"]), &no_environment),
            Err(CliError::Usage(_))
        ));
    }
}

#[test]
fn configured_flags_and_xoptions_are_published_on_the_thread() {
    let mut vm = start(config(Driver::Match, false, false));
    assert_eq!(vm::program::flags(&vm), Flags::default());
    assert_eq!(vm.rt.shared().cpu_count, -1);
    let run = invocation(
        &[
            "-OO",
            "-u",
            "-X",
            "dev",
            "-X",
            "k=v",
            "-X",
            "int_max_str_digits=0",
            "-X",
            "cpu_count=3",
            "-c",
            "pass",
        ],
        &no_environment,
    );
    vm::program::configure(&mut vm, &run).expect("configure");
    assert_eq!(vm::program::flags(&vm), run.flags);
    assert_eq!(vm.rt.shared().int_max_str_digits, 0);
    assert_eq!(vm.rt.shared().cpu_count, 3);
    assert_eq!(vm::source::compile_options(&vm).optimize, 2);
    let options = vm::program::xoptions(&mut vm).expect("xoptions");
    let options = objects::Gc::<objects::dict::Dict>::downcast(options).expect("dict");
    let key = string::from_str(&mut vm.rt, "dev").expect("key");
    assert_eq!(
        objects::dict::lookup(&mut vm.rt, options, key).expect("lookup"),
        Some(Value::TRUE)
    );
    let key = string::from_str(&mut vm.rt, "k").expect("key");
    let value = objects::dict::lookup(&mut vm.rt, options, key)
        .expect("lookup")
        .expect("k");
    assert_eq!(text(value), "v");
}

#[test]
fn interactive_and_faulthandler_flags() {
    let run = invocation(&["-qi", "-c", "pass"], &no_environment);
    assert!(run.flags.inspect && run.flags.interactive && run.flags.quiet);
    let environment =
        |name: &str| matches!(name, "PYTHONINSPECT" | "PYTHONFAULTHANDLER").then(|| "1".to_owned());
    let run = invocation(&["-c", "pass"], &environment);
    assert!(run.flags.inspect && !run.flags.interactive && run.flags.fault_handler);
    let ignored = invocation(&["-E", "-c", "pass"], &environment);
    assert!(!ignored.flags.inspect && !ignored.flags.fault_handler);
    let option = invocation(&["-X", "faulthandler", "-c", "pass"], &no_environment);
    assert!(option.flags.fault_handler);
}

/// `codeop.compile_command` decisions, probed on CPython 3.15.2 with
/// `compile(source, '<x>', 'single', 0x4200)`.
#[test]
fn interactive_input_is_classified_as_codeop_needs() {
    use frontend::ast::Mode;
    use vm::source::{InputState, input_state};
    for (source, expected) in [
        ("x = 1", InputState::Parses),
        ("if 1:\n  x = 1\n", InputState::Parses),
        ("def f():\n  pass\n\n", InputState::Parses),
        ("if 1:\n  x = 1", InputState::OpenBlock),
        ("def f():\n  pass", InputState::OpenBlock),
        ("if 1:", InputState::NeedsMore),
        ("if 1:\n", InputState::NeedsMore),
        ("x = (", InputState::NeedsMore),
        ("x = [1,\n2", InputState::NeedsMore),
        ("1+", InputState::NeedsMore),
        ("x = \\\n", InputState::NeedsMore),
        ("x = '''abc\n", InputState::NeedsMore),
        ("@dec\n", InputState::NeedsMore),
        ("try:\n  pass\n", InputState::NeedsMore),
        ("if 1:\n  pass\nelse:", InputState::NeedsMore),
        ("lambda:", InputState::NeedsMore),
        ("1+\n", InputState::Invalid),
        ("'abc\n", InputState::Invalid),
        ("def f(:\n", InputState::Invalid),
        ("if 1:\n  x = 1\n y = 2\n", InputState::Invalid),
        ("  x = 1\n", InputState::Invalid),
    ] {
        assert_eq!(
            input_state(source, Mode::Interactive, true),
            expected,
            "{source:?}"
        );
    }
    // Without `PyCF_DONT_IMPLY_DEDENT` the end of input closes the block.
    assert_eq!(
        input_state("if 1:\n  x = 1", Mode::Interactive, false),
        InputState::Parses
    );
}

static NEXT_DIRECTORY: AtomicUsize = AtomicUsize::new(0);

/// A fresh temporary directory (removed by the caller).
fn temporary_directory() -> std::path::PathBuf {
    let directory = env::temp_dir().join(format!(
        "x2-program-{}-{}",
        std::process::id(),
        NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&directory).expect("temporary directory");
    directory
        .canonicalize()
        .expect("canonical temporary directory")
}

#[test]
fn installation_is_located_as_cpython_getpath_does() {
    let root = temporary_directory();
    let real = root.join("real");
    std::fs::create_dir_all(&real).expect("real dir");
    let binary = real.join("x2");
    std::fs::write(&binary, b"").expect("binary");
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755))
            .expect("executable");
    }
    let binary_text = binary.to_string_lossy().into_owned();
    // Not a venv: argv[0] with a slash is made absolute against the current directory.
    let plain = vm::program::locate("real/./x2", &root, None, None);
    assert_eq!(plain.executable, binary_text);
    assert_eq!(plain.base_executable, binary_text);
    assert_eq!(plain.venv_prefix, None);
    // A bare name is looked up on PATH.
    let path_variable = format!("/nonexistent:{}", real.display());
    let found = vm::program::locate("x2", &root, Some(&path_variable), None);
    assert_eq!(found.executable, binary_text);
    // A venv: `bin/x2` symlinks to the binary and `pyvenv.cfg` (with `home`) sits one
    // level up; the symlink is not resolved for `sys.executable`.
    let venv = root.join("venv");
    std::fs::create_dir_all(venv.join("bin")).expect("venv bin");
    std::fs::write(
        venv.join("pyvenv.cfg"),
        "home = /opt/python/bin\ninclude-system-site-packages = false\n",
    )
    .expect("pyvenv.cfg");
    let link = venv.join("bin").join("x2");
    std::os::unix::fs::symlink(&binary, &link).expect("symlink");
    let located = vm::program::locate(&link.to_string_lossy(), &root, None, None);
    assert_eq!(located.executable, link.to_string_lossy());
    assert_eq!(located.base_executable, binary_text);
    assert_eq!(
        located.venv_prefix.as_deref(),
        Some(venv.to_string_lossy().as_ref())
    );
    // `venv --copies` of a binary named otherwise: `bin/python` is a copy and `<home>/python`
    // does not exist, so the base is the `executable` `venv` recorded.
    let copy = venv.join("bin").join("python");
    std::fs::copy(&binary, &copy).expect("copy");
    std::fs::write(
        venv.join("pyvenv.cfg"),
        format!(
            "home = {}\nexecutable = {binary_text}\n",
            root.join("nowhere").display()
        ),
    )
    .expect("pyvenv.cfg");
    let copied = vm::program::locate(&copy.to_string_lossy(), &root, None, None);
    assert_eq!(copied.executable, copy.to_string_lossy());
    assert_eq!(copied.base_executable, binary_text);
    // A `pyvenv.cfg` without `home` is not a venv.
    std::fs::write(venv.join("pyvenv.cfg"), "version = 3.15.2\n").expect("pyvenv.cfg");
    let no_home = vm::program::locate(&link.to_string_lossy(), &root, None, None);
    assert_eq!(no_home.venv_prefix, None);
    let _ = std::fs::remove_dir_all(&root);
}

/// `-X tracemalloc[=N]` and `PYTHONTRACEMALLOC` (CPython 3.15.2: a bare option is 1, 0 does
/// not trace, a negative or non-numeric count is a fatal configuration error).
#[test]
fn tracemalloc_frame_counts() {
    assert_eq!(invocation(&["-c", "pass"], &no_environment).tracemalloc, 0);
    assert_eq!(
        invocation(&["-X", "tracemalloc", "-c", "pass"], &no_environment).tracemalloc,
        1
    );
    assert_eq!(
        invocation(&["-X", "tracemalloc=0", "-c", "pass"], &no_environment).tracemalloc,
        0
    );
    let environment = |name: &str| (name == "PYTHONTRACEMALLOC").then(|| "3".to_owned());
    assert_eq!(invocation(&["-c", "pass"], &environment).tracemalloc, 3);
    assert_eq!(
        invocation(&["-X", "tracemalloc=5", "-c", "pass"], &environment).tracemalloc,
        5
    );
    assert_eq!(
        invocation(&["-E", "-c", "pass"], &environment).tracemalloc,
        0
    );
    for value in ["x", "-1"] {
        let option = format!("tracemalloc={value}");
        match parse_command_line(&args(&["-X", &option, "-c", "pass"]), &no_environment) {
            Err(CliError::Fatal(text)) => assert_eq!(
                text,
                "Fatal Python error: config_init_tracemalloc: -X tracemalloc=NFRAME: invalid number of frames\nPython runtime state: preinitialized\n\n"
            ),
            other => panic!("expected a fatal error, got {other:?}"),
        }
    }
    let invalid = |name: &str| (name == "PYTHONTRACEMALLOC").then(|| "x".to_owned());
    match parse_command_line(&args(&["-c", "pass"]), &invalid) {
        Err(CliError::Fatal(text)) => {
            assert!(
                text.contains(
                    "config_init_tracemalloc: PYTHONTRACEMALLOC: invalid number of frames"
                )
            );
        }
        other => panic!("expected a fatal error, got {other:?}"),
    }
}

/// CPython 3.15.2: UTF-8 mode is on by default (`-X utf8=0`/`PYTHONUTF8=0` turn it off);
/// `-X mp_start_method` and `X2_MP_START_METHOD` (ADR 0169) take `fork`, `spawn` or
/// `forkserver`: the option is kept in `sys._xoptions`, anything else is a fatal start-up
/// error, the option is looked at before the variable, and `-E`/`-I` ignore the variable.
#[test]
fn mp_start_method_values_are_checked_at_start_up() {
    let variable = |value: &'static str| {
        move |name: &str| (name == "X2_MP_START_METHOD").then(|| value.to_owned())
    };
    for method in ["fork", "spawn", "forkserver"] {
        let option = format!("mp_start_method={method}");
        let run = invocation(&["-X", &option, "-c", "pass"], &no_environment);
        assert_eq!(
            run.xoptions,
            [("mp_start_method".to_owned(), Some(method.to_owned()))]
        );
        assert!(
            invocation(&["-c", "pass"], &variable(method))
                .xoptions
                .is_empty()
        );
    }
    let fatal = |origin: &str| {
        format!(
            "Fatal Python error: config_init_mp_start_method: {origin}: invalid value; \
             expected 'fork', 'spawn' or 'forkserver'\nPython runtime state: preinitialized\n\n"
        )
    };
    let rejected = |items: &[&str], env: &dyn Fn(&str) -> Option<String>, origin: &str| {
        match parse_command_line(&args(items), env) {
            Err(CliError::Fatal(message)) => assert_eq!(message, fatal(origin), "{items:?}"),
            other => panic!("expected a fatal error for {items:?}, got {other:?}"),
        }
    };
    let option = "-X mp_start_method";
    rejected(
        &["-X", "mp_start_method=threads", "-c", "pass"],
        &no_environment,
        option,
    );
    rejected(
        &["-X", "mp_start_method=Fork", "-c", "pass"],
        &no_environment,
        option,
    );
    rejected(
        &["-X", "mp_start_method=", "-c", "pass"],
        &no_environment,
        option,
    );
    rejected(
        &["-X", "mp_start_method", "-c", "pass"],
        &no_environment,
        option,
    );
    rejected(&["-c", "pass"], &variable("threads"), "X2_MP_START_METHOD");
    // The option decides alone when given: a bad variable is then not looked at, and a good
    // one does not excuse a bad option.
    invocation(
        &["-X", "mp_start_method=spawn", "-c", "pass"],
        &variable("threads"),
    );
    rejected(
        &["-X", "mp_start_method=threads", "-c", "pass"],
        &variable("fork"),
        option,
    );
    // An empty variable is unset, and `-E`/`-I` do not read it.
    invocation(&["-c", "pass"], &variable(""));
    invocation(&["-E", "-c", "pass"], &variable("threads"));
    invocation(&["-I", "-c", "pass"], &variable("threads"));
}

/// `-X x2_leaves` and `X2_LEAVES` take `on` or `off`; the option wins over the variable,
/// `-E` ignores the variable, and anything else is a fatal start-up error.
#[test]
fn x2_leaves_turns_the_leaf_accelerators_off() {
    let variable =
        |value: &'static str| move |name: &str| (name == "X2_LEAVES").then(|| value.to_owned());
    let off = |items: &[&str], env: &dyn Fn(&str) -> Option<String>| {
        invocation(items, env).leaves_off
    };
    assert!(!off(&["-c", "pass"], &no_environment));
    assert!(off(&["-X", "x2_leaves=off", "-c", "pass"], &no_environment));
    assert!(!off(&["-X", "x2_leaves=on", "-c", "pass"], &no_environment));
    assert!(off(&["-c", "pass"], &variable("off")));
    assert!(!off(&["-X", "x2_leaves=on", "-c", "pass"], &variable("off")));
    assert!(!off(&["-E", "-c", "pass"], &variable("off")));
    assert_eq!(
        invocation(&["-X", "x2_leaves=off", "-c", "pass"], &no_environment).xoptions,
        [("x2_leaves".to_owned(), Some("off".to_owned()))]
    );
    let rejected = |items: &[&str], env: &dyn Fn(&str) -> Option<String>, origin: &str| {
        match parse_command_line(&args(items), env) {
            Err(CliError::Fatal(message)) => assert_eq!(
                message,
                format!(
                    "Fatal Python error: config_init_x2_leaves: {origin}: invalid value; \
                     expected 'on' or 'off'\nPython runtime state: preinitialized\n\n"
                ),
                "{items:?}"
            ),
            other => panic!("expected a fatal error for {items:?}, got {other:?}"),
        }
    };
    rejected(&["-X", "x2_leaves", "-c", "pass"], &no_environment, "-X x2_leaves");
    rejected(&["-X", "x2_leaves=0", "-c", "pass"], &no_environment, "-X x2_leaves");
    rejected(&["-c", "pass"], &variable("no"), "X2_LEAVES");
}

/// `-X native_stdlib` and `X2_NATIVE_STDLIB` take `on`, `off` or module names; the option wins
/// over the variable, `-E` ignores the variable, and anything else is a fatal start-up error.
#[test]
fn native_stdlib_chooses_the_ports_that_run() {
    use vm::import::NativeStdlib;
    let variable = |value: &'static str| {
        move |name: &str| (name == "X2_NATIVE_STDLIB").then(|| value.to_owned())
    };
    let setting = |items: &[&str], env: &dyn Fn(&str) -> Option<String>| {
        invocation(items, env).native_stdlib
    };
    let except = |names: &[&str]| NativeStdlib::Except(names.iter().map(|&name| name.to_owned()).collect());
    assert_eq!(setting(&["-c", "pass"], &no_environment), NativeStdlib::On);
    assert_eq!(setting(&["-X", "native_stdlib=off", "-c", "pass"], &no_environment), NativeStdlib::Off);
    assert_eq!(
        setting(&["-X", "native_stdlib=json,http.client", "-c", "pass"], &no_environment),
        except(&["json", "http.client"])
    );
    assert_eq!(setting(&["-c", "pass"], &variable("enum")), except(&["enum"]));
    assert_eq!(setting(&["-X", "native_stdlib=on", "-c", "pass"], &variable("off")), NativeStdlib::On);
    assert_eq!(setting(&["-E", "-c", "pass"], &variable("off")), NativeStdlib::On);
    let rejected = |items: &[&str], env: &dyn Fn(&str) -> Option<String>, origin: &str| {
        match parse_command_line(&args(items), env) {
            Err(CliError::Fatal(message)) => assert_eq!(
                message,
                format!(
                    "Fatal Python error: config_init_native_stdlib: {origin}: invalid value; \
                     expected 'on', 'off' or a comma-separated list of module names\n\
                     Python runtime state: preinitialized\n\n"
                ),
                "{items:?}"
            ),
            other => panic!("expected a fatal error for {items:?}, got {other:?}"),
        }
    };
    rejected(&["-X", "native_stdlib", "-c", "pass"], &no_environment, "-X native_stdlib");
    rejected(&["-X", "native_stdlib=json,", "-c", "pass"], &no_environment, "-X native_stdlib");
    rejected(&["-X", "native_stdlib=1json", "-c", "pass"], &no_environment, "-X native_stdlib");
    rejected(&["-c", "pass"], &variable("http..client"), "X2_NATIVE_STDLIB");
}

/// `-X lazy_imports`/`PYTHON_LAZY_IMPORTS` take `all` or `normal`; `-X pathconfig_warnings`
/// takes 0, 1 or an empty value.
/// One rejected lazy-imports setting: arguments, environment lookup and the fatal error.
type LazyImportsCase<'a> = (&'a [&'a str], &'a dyn Fn(&str) -> Option<String>, &'a str);

#[test]
fn utf8_default_lazy_imports_and_pathconfig_warnings() {
    assert!(invocation(&["-c", "pass"], &no_environment).flags.utf8_mode);
    assert!(Flags::default().utf8_mode);
    assert!(
        !invocation(&["-X", "utf8=0", "-c", "pass"], &no_environment)
            .flags
            .utf8_mode
    );
    let utf8_off = |name: &str| (name == "PYTHONUTF8").then(|| "0".to_owned());
    assert!(!invocation(&["-c", "pass"], &utf8_off).flags.utf8_mode);
    assert!(invocation(&["-E", "-c", "pass"], &utf8_off).flags.utf8_mode);
    assert!(
        !invocation(&["-c", "pass"], &no_environment)
            .flags
            .lazy_imports
    );
    assert!(
        invocation(&["-X", "lazy_imports=all", "-c", "pass"], &no_environment)
            .flags
            .lazy_imports
    );
    assert!(
        !invocation(
            &["-X", "lazy_imports=normal", "-c", "pass"],
            &no_environment
        )
        .flags
        .lazy_imports
    );
    let lazy_all = |name: &str| (name == "PYTHON_LAZY_IMPORTS").then(|| "all".to_owned());
    assert!(invocation(&["-c", "pass"], &lazy_all).flags.lazy_imports);
    let lazy_bad = |name: &str| (name == "PYTHON_LAZY_IMPORTS").then(|| "none".to_owned());
    let cases: [LazyImportsCase<'_>; 5] = [
        (
            &["-X", "lazy_imports=none", "-c", "pass"][..],
            &no_environment,
            "Fatal Python error: config_init_lazy_imports: -X lazy_imports: invalid value; expected 'all' or 'normal'\nPython runtime state: preinitialized\n\n",
        ),
        (
            &["-X", "lazy_imports", "-c", "pass"][..],
            &no_environment,
            "Fatal Python error: config_init_lazy_imports: -X lazy_imports: invalid value; expected 'all' or 'normal'\nPython runtime state: preinitialized\n\n",
        ),
        (
            &["-c", "pass"][..],
            &lazy_bad,
            "Fatal Python error: config_init_lazy_imports: PYTHON_LAZY_IMPORTS: invalid value; expected 'all' or 'normal'\nPython runtime state: preinitialized\n\n",
        ),
        (
            &["-X", "pathconfig_warnings=2", "-c", "pass"][..],
            &no_environment,
            "Fatal Python error: config_init_pathconfig_warnings: -X pathconfig_warnings=n: n is missing or invalid\nPython runtime state: preinitialized\n\n",
        ),
        (
            &["-X", "pathconfig_warnings", "-c", "pass"][..],
            &no_environment,
            "Fatal Python error: config_init_pathconfig_warnings: -X pathconfig_warnings=n: n is missing or invalid\nPython runtime state: preinitialized\n\n",
        ),
    ];
    for (arguments, environment, expected) in cases {
        match parse_command_line(&args(arguments), environment) {
            Err(CliError::Fatal(text)) => assert_eq!(text, expected, "{arguments:?}"),
            other => panic!("expected a fatal error for {arguments:?}, got {other:?}"),
        }
    }
    let warnings_bad = |name: &str| (name == "PYTHON_PATHCONFIG_WARNINGS").then(|| "x".to_owned());
    match parse_command_line(&args(&["-c", "pass"]), &warnings_bad) {
        Err(CliError::Fatal(text)) => assert_eq!(
            text,
            "Fatal Python error: config_init_pathconfig_warnings: PYTHON_PATHCONFIG_WARNINGS=N: N is missing or invalid\nPython runtime state: preinitialized\n\n"
        ),
        other => panic!("expected a fatal error, got {other:?}"),
    }
    for value in ["0", "1", "", " 1", "01"] {
        let option = format!("pathconfig_warnings={value}");
        invocation(&["-X", &option, "-c", "pass"], &no_environment);
    }
}

/// `-v`, `-X importtime`, `-X frozen_modules` and the `--help-*` texts (CPython 3.15.2).
#[test]
fn verbose_importtime_frozen_modules_and_help_texts() {
    let run = invocation(&["-vv", "-c", "pass"], &no_environment);
    assert_eq!(run.flags.verbose, 2);
    let environment = |name: &str| (name == "PYTHONVERBOSE").then(|| "x".to_owned());
    assert_eq!(invocation(&["-c", "pass"], &environment).flags.verbose, 1);
    for (option, level) in [("importtime", 1), ("importtime=2", 2), ("importtime=x", 1)] {
        let run = invocation(&["-X", option, "-c", "pass"], &no_environment);
        assert_eq!(run.flags.import_time, level, "{option}");
    }
    match parse_command_line(
        &args(&["-X", "importtime=3", "-c", "pass"]),
        &no_environment,
    ) {
        Err(CliError::Fatal(text)) => assert_eq!(
            text,
            "Fatal Python error: config_init_import_time: -X importtime: values other than 1 and 2 are reserved for future use.\nPython runtime state: preinitialized\n\n"
        ),
        other => panic!("expected a fatal error, got {other:?}"),
    }
    let profile = |name: &str| (name == "PYTHONPROFILEIMPORTTIME").then(|| "2".to_owned());
    assert_eq!(invocation(&["-c", "pass"], &profile).flags.import_time, 2);
    for value in ["on", "off"] {
        let option = format!("frozen_modules={value}");
        invocation(&["-X", &option, "-c", "pass"], &no_environment);
    }
    match parse_command_line(
        &args(&["-X", "frozen_modules=bad", "-c", "pass"]),
        &no_environment,
    ) {
        Err(CliError::Fatal(text)) => assert_eq!(
            text,
            "Fatal Python error: bad value for option -X frozen_modules (expected \"on\" or \"off\")\nPython runtime state: preinitialized\n\n"
        ),
        other => panic!("expected a fatal error, got {other:?}"),
    }
    for (option, start, cpu_count_help) in [
        (
            "--help-env",
            "Environment variables that change behavior:\n",
            "PYTHON_CPU_COUNT: override the return value of os.cpu_count() (-X cpu_count)",
        ),
        (
            "--help-xoptions",
            "The following implementation-specific options are available:\n",
            "-X cpu_count=N: override the return value of os.cpu_count();",
        ),
        ("--help-all", "usage: ", "-X cpu_count=N:"),
    ] {
        match parse_command_line(&args(&[option]), &no_environment) {
            Ok(Command::Print(text)) => {
                assert!(text.starts_with(start), "{option}");
                assert!(text.contains(cpu_count_help), "{option}");
                if option == "--help-all" {
                    assert!(text.contains("--js-keep-dead-locals"));
                }
            }
            other => panic!("expected help text for {option}, got {other:?}"),
        }
    }
}
