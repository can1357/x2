//! `-X mp_start_method=…` and `X2_MP_START_METHOD` choose the start method
//! `multiprocessing` uses by default (ADR 0169).
//!
//! Each case runs `x2` once. The values compared with are CPython 3.15.2's for the same
//! calls where the setting does not exist (the platform default, an explicit
//! `set_start_method`), and the setting's own name elsewhere.

mod support;

use std::path::PathBuf;
use std::process::{Command, Output};

/// What CPython 3.15 starts processes with here when nothing chooses.
const PLATFORM_DEFAULT: &str = if cfg!(target_os = "macos") {
    "spawn"
} else {
    "forkserver"
};

const VARIABLE: &str = "X2_MP_START_METHOD";

/// Prints the default start method three ways, then the list of all of them.
const REPORT: &str = "import multiprocessing as mp
print(mp.get_all_start_methods()[0], mp.get_context().get_start_method(), mp.get_start_method())
print(sorted(mp.get_all_start_methods()))
";

/// Runs `x2` with `args` and, when given, the variable set to `variable`.
fn x2(args: &[&str], variable: Option<&str>) -> Output {
    let mut command = Command::new(support::x2());
    command
        .args(args)
        .env_remove(VARIABLE)
        .env_remove("X2_OWN_LIB");
    if let Some(value) = variable {
        command.env(VARIABLE, value);
    }
    command.output().expect("run x2")
}

/// The standard output of a run that must succeed.
fn stdout(args: &[&str], variable: Option<&str>) -> String {
    let output = x2(args, variable);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{args:?} {variable:?}: {stderr}");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// What [`REPORT`] prints when the default is `method`.
fn report(method: &str) -> String {
    format!("{method} {method} {method}\n['fork', 'forkserver', 'spawn']\n")
}

#[test]
fn the_platform_default_stands_without_the_setting() {
    assert_eq!(stdout(&["-c", REPORT], None), report(PLATFORM_DEFAULT));
    assert_eq!(stdout(&["-c", REPORT], Some("")), report(PLATFORM_DEFAULT));
}

#[test]
fn the_variable_and_the_option_each_choose_the_default() {
    for method in ["fork", "spawn", "forkserver"] {
        assert_eq!(stdout(&["-c", REPORT], Some(method)), report(method));
        let option = format!("mp_start_method={method}");
        assert_eq!(stdout(&["-X", &option, "-c", REPORT], None), report(method));
    }
}

#[test]
fn the_option_wins_and_isolation_ignores_the_variable() {
    let option = ["-X", "mp_start_method=spawn", "-c", REPORT];
    assert_eq!(stdout(&option, Some("fork")), report("spawn"));
    for isolated in ["-E", "-I"] {
        assert_eq!(
            stdout(&[isolated, "-c", REPORT], Some("fork")),
            report(PLATFORM_DEFAULT)
        );
        // Not even an unusable value is read.
        assert_eq!(
            stdout(&[isolated, "-c", REPORT], Some("threads")),
            report(PLATFORM_DEFAULT)
        );
        assert_eq!(
            stdout(
                &[isolated, "-X", "mp_start_method=fork", "-c", REPORT],
                Some("spawn")
            ),
            report("fork")
        );
    }
}

#[test]
fn an_explicit_choice_still_wins() {
    let explicit = "import multiprocessing as mp
print(mp.get_context('spawn').get_start_method(), mp.get_start_method(allow_none=True))
mp.set_start_method('forkserver')
print(mp.get_start_method(), mp.get_context().get_start_method(), mp.get_all_start_methods()[0])
try:
    mp.set_start_method('spawn')
except RuntimeError as error:
    print(error)
mp.set_start_method(None, force=True)
print(mp.get_start_method())
";
    assert_eq!(
        stdout(&["-c", explicit], Some("fork")),
        "spawn None\nforkserver forkserver fork\ncontext has already been set\nfork\n"
    );
}

#[test]
fn an_unusable_value_stops_the_start_up() {
    let fatal = |origin: &str| {
        format!(
            "Fatal Python error: config_init_mp_start_method: {origin}: invalid value; \
             expected 'fork', 'spawn' or 'forkserver'\nPython runtime state: preinitialized\n\n"
        )
    };
    let cases: [(&[&str], Option<&str>, &str); 4] = [
        (&["-c", "print('ran')"], Some("threads"), VARIABLE),
        (
            &["-X", "mp_start_method=threads", "-c", "print('ran')"],
            None,
            "-X mp_start_method",
        ),
        (
            &["-X", "mp_start_method", "-c", "print('ran')"],
            None,
            "-X mp_start_method",
        ),
        (
            &["-X", "mp_start_method=", "-c", "print('ran')"],
            Some("fork"),
            "-X mp_start_method",
        ),
    ];
    for (args, variable, origin) in cases {
        let output = x2(args, variable);
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        assert_eq!(String::from_utf8_lossy(&output.stdout), "", "{args:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            fatal(origin),
            "{args:?}"
        );
    }
}

#[test]
fn a_value_that_turns_unusable_later_is_an_error_at_first_use() {
    let later = "import os, multiprocessing as mp
os.environ['X2_MP_START_METHOD'] = 'threads'
try:
    mp.get_start_method()
except ValueError as error:
    print(error)
os.environ['X2_MP_START_METHOD'] = 'fork'
print(mp.get_start_method())
";
    assert_eq!(
        stdout(&["-c", later], None),
        "X2_MP_START_METHOD: cannot find context for 'threads'\nfork\n"
    );
}

#[test]
fn the_setting_is_refused_when_x2_modules_are_off() {
    let output = Command::new(support::x2())
        .args(["-c", "print('ran')"])
        .env(VARIABLE, "fork")
        .env("X2_OWN_LIB", "0")
        .output()
        .expect("run x2");
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(String::from_utf8_lossy(&output.stdout), "");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.ends_with(
            "RuntimeError: X2_MP_START_METHOD needs x2's own multiprocessing.context, which \
             cannot be imported (X2_OWN_LIB=0 is set, or no user cache directory is writable)\n"
        ),
        "{stderr}"
    );
    // Without the setting the pinned standard library's module is used, as before.
    let plain = Command::new(support::x2())
        .args(["-c", REPORT])
        .env_remove(VARIABLE)
        .env("X2_OWN_LIB", "0")
        .output()
        .expect("run x2");
    assert_eq!(
        String::from_utf8_lossy(&plain.stdout),
        report(PLATFORM_DEFAULT)
    );
}

/// A script whose spawned and fork-server children report the default they see, the method
/// they were started with (which `multiprocessing` makes their own) and the option.
fn children_script() -> PathBuf {
    let directory =
        std::env::temp_dir().join(format!("x2_mp_start_method_{}", std::process::id()));
    std::fs::create_dir_all(&directory).expect("make the script directory");
    let script = directory.join("children.py");
    std::fs::write(
        &script,
        "import multiprocessing as mp
import sys

def report(queue):
    import multiprocessing
    queue.put((multiprocessing.get_all_start_methods()[0],
               multiprocessing.get_start_method(),
               sys._xoptions.get('mp_start_method')))

if __name__ == '__main__':
    print('parent', mp.get_all_start_methods()[0])
    for name in ('spawn', 'forkserver'):
        context = mp.get_context(name)
        queue = context.Queue()
        child = context.Process(target=report, args=(queue,))
        child.start()
        print(name, queue.get(timeout=120))
        child.join()
",
    )
    .expect("write the script");
    script
}

#[test]
fn spawned_and_fork_server_children_see_the_same_default() {
    let script = children_script();
    let script = script.to_str().expect("a UTF-8 temporary path");
    // The variable is inherited; the option travels in the child's command line, which
    // `subprocess._args_from_interpreter_flags` builds from `sys._xoptions`.
    assert_eq!(
        stdout(&[script], Some("fork")),
        "parent fork\nspawn ('fork', 'spawn', None)\nforkserver ('fork', 'forkserver', None)\n"
    );
    assert_eq!(
        stdout(&["-X", "mp_start_method=fork", script], None),
        "parent fork\nspawn ('fork', 'spawn', 'fork')\nforkserver ('fork', 'forkserver', 'fork')\n"
    );
    // Isolation reaches the children too: `-E` is in their command line, the option beside it.
    assert_eq!(
        stdout(&["-E", "-X", "mp_start_method=fork", script], Some("spawn")),
        "parent fork\nspawn ('fork', 'spawn', 'fork')\nforkserver ('fork', 'forkserver', 'fork')\n"
    );
    std::fs::remove_dir_all(
        PathBuf::from(script)
            .parent()
            .expect("the script directory"),
    )
    .expect("remove the script directory");
}
