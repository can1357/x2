//! `-X x2_leaves=off` and `X2_LEAVES=off` make the `_x2_*` leaf accelerators refuse to
//! import, so the owned library modules run their Python reference code
//! (`docs/contracts/builtins.md`, "Leaf accelerators").
//!
//! Each case runs `x2` once with and without the switch; the result must not depend on it.
//! `http.client` parses headers through its leaf `_x2_http` or its Python reference code.

mod support;

use std::process::Command;

const VARIABLE: &str = "X2_LEAVES";

/// Reports whether `_x2_http` imports and is a builtin module, whether `http.client` bound its
/// leaves, and the headers it parses.
const REPORT: &str = "import io, sys, http.client
try:
    import _x2_http
    print('leaf imports')
except ModuleNotFoundError as error:
    print(type(error).__name__, error.name)
print('_x2_http' in sys.builtin_module_names, http.client._buffered_fields is not None)
message = http.client.parse_headers(io.BytesIO(b'Host: a\\r\\nContent-Length: 2\\r\\nX: y\\r\\n\\r\\n'))
print(message.items(), message['content-length'])
";

const HEADERS: &str = "[('Host', 'a'), ('Content-Length', '2'), ('X', 'y')] 2\n";

/// The standard output of `x2 args` with the variable set to `variable`, which must succeed.
fn stdout(args: &[&str], variable: Option<&str>) -> String {
    let mut command = Command::new(support::x2());
    command.args(args).env_remove(VARIABLE);
    if let Some(value) = variable {
        command.env(VARIABLE, value);
    }
    let output = command.output().expect("run x2");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{args:?} {variable:?}: {stderr}");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn leaves_load_by_default() {
    let on = format!("leaf imports\nTrue True\n{HEADERS}");
    assert_eq!(stdout(&["-c", REPORT], None), on);
    assert_eq!(stdout(&["-X", "x2_leaves=on", "-c", REPORT], Some("off")), on);
}

#[test]
fn leaves_off_runs_the_reference_code() {
    let off = format!("ModuleNotFoundError _x2_http\nFalse False\n{HEADERS}");
    assert_eq!(stdout(&["-X", "x2_leaves=off", "-c", REPORT], None), off);
    assert_eq!(stdout(&["-c", REPORT], Some("off")), off);
}

/// Reports whether x2's `re` bound `_x2_re.compile_source`, and what a pattern compiled
/// through it (or, without the leaf, through `re._compiler`) shows: the same either way.
const RE_REPORT: &str = r"import pickle, re
print(re._compile_source is not None)
p = re.compile(r'(?P<word>\w+)-(\d+)', re.I)
print(p.pattern, p.flags, p.groups, dict(p.groupindex), p.match('Ab-12').groups())
print(pickle.loads(pickle.dumps(p)) is p, re.compile(b'[a-z]+', re.L).flags)
";

const RE_PATTERN: &str = "(?P<word>\\w+)-(\\d+) 34 2 {'word': 1} ('Ab', '12')\nFalse 4\n";

#[test]
fn re_compiles_the_same_with_and_without_its_leaf() {
    assert_eq!(stdout(&["-c", RE_REPORT], None), format!("True\n{RE_PATTERN}"));
    assert_eq!(
        stdout(&["-X", "x2_leaves=off", "-c", RE_REPORT], None),
        format!("False\n{RE_PATTERN}")
    );
}
