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
