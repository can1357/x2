//! `x2 DIR` and `x2 app.zip` run the path's `__main__` module (CPython's
//! `pymain_get_importer`): the path is `sys.path[0]`, `__main__.__spec__.name` is `__main__`.
//! Standalone `.pyc` scripts instead have script metadata and use their stored optimization.

mod support;

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

fn run(executable: &Path, args: &[&str], cwd: &Path) -> Output {
    Command::new(executable)
        .args(args)
        .current_dir(cwd)
        .output()
        .expect("run interpreter")
}

fn x2(args: &[&str], cwd: &Path) -> Output {
    run(&support::x2(), args, cwd)
}

#[test]
fn directories_and_zip_files_run_their_main_module() {
    let root = std::env::temp_dir().join(format!("x2_main_importer_{}", std::process::id()));
    let app = root.join("app");
    std::fs::create_dir_all(&app).expect("make the app directory");
    std::fs::create_dir_all(root.join("empty")).expect("make the empty directory");
    std::fs::write(
        app.join("__main__.py"),
        "import sys\nprint(__name__, __spec__.name, sys.path[0] == __file__.rsplit('/', 1)[0], sys.argv[1:])\n",
    )
    .expect("write __main__");
    let zipped = x2(
        &[
            "-c",
            "import zipfile\nwith zipfile.ZipFile('app.zip', 'w') as z: z.write('app/__main__.py', '__main__.py')",
        ],
        &root,
    );
    assert!(
        zipped.status.success(),
        "{}",
        String::from_utf8_lossy(&zipped.stderr)
    );

    for target in ["app", "app.zip"] {
        let output = x2(&[target, "x"], &root);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{target}: {stderr}");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "__main__ __main__ True ['x']\n",
            "{target}: {stderr}"
        );
    }
    let missing = x2(&["empty"], &root);
    assert_eq!(missing.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&missing.stderr);
    assert!(
        stderr.contains(": can't find '__main__' module in '"),
        "{stderr}"
    );
    assert!(stderr.trim_end().ends_with("/empty'"), "{stderr}");
    let _ = std::fs::remove_dir_all(&root);
}

fn oracle() -> PathBuf {
    let pin = include_str!("../../../corpus/ORACLE").trim();
    let output = Command::new("uv")
        .args(["python", "find", pin])
        .output()
        .expect("find CPython");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    PathBuf::from(
        String::from_utf8(output.stdout)
            .expect("oracle path")
            .trim(),
    )
}

fn success(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("UTF-8 output")
}

#[test]
fn command_and_stdin_can_twin_without_enabling_source_retention() {
    let program = r"
def f(x):
    'Discarded by -OO.'
    assert x
    return x + 1

import sys
code = f.__code__
if sys.implementation.name == 'x2':
    from _x2 import cpython_code
    code = cpython_code(code)
print(code.co_code.hex(), f(2))
";
    let py = oracle();
    let x2 = support::x2();
    let root = std::env::temp_dir();
    let args = ["-I", "-S", "-OO", "-c", program];
    let expected = success(run(&py, &args, &root));
    assert_eq!(success(run(&x2, &args, &root)), expected);

    let mut child = Command::new(x2)
        .args(["-I", "-S", "-OO", "-"])
        .current_dir(root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run stdin program");
    child
        .stdin
        .take()
        .expect("stdin pipe")
        .write_all(program.as_bytes())
        .expect("send stdin program");
    assert_eq!(
        success(child.wait_with_output().expect("read stdin result")),
        expected
    );
}

#[test]
fn pyc_main_matches_cpython_script_metadata_and_uses_the_stored_optimization() {
    let root = std::env::temp_dir().join(format!("x2_pyc_main_{}", std::process::id()));
    std::fs::create_dir_all(&root).expect("make temp directory");
    let path = root.join("app.pyc");
    std::fs::write(
        root.join("app.py"),
        r#"
"""compiled docstring"""
import sys
print(tuple(name in sys.modules for name in (
    '_frozen_importlib', '_frozen_importlib_external', 'marshal', '_imp', '_contextvars')))
print(__name__, __file__, __spec__, '__cached__' in globals(), __package__, sys.argv)
print(type(__loader__).__module__, type(__loader__).__name__, __loader__.name, __loader__.path)
print(__debug__, repr(__doc__), sys.flags.optimize)
print(__loader__.get_filename('__main__') == __file__)
import importlib.machinery as machinery
import _frozen_importlib_external as external
print(type(__loader__) is getattr(machinery, type(__loader__).__name__))
print(sys.modules['_frozen_importlib_external'] is external)
"#,
    )
    .expect("write script");
    let py = oracle();
    let bin = support::x2();
    for (compile_opt, run_opt, optimize) in [
        ("-OO", "-B", ""),
        ("-B", "-OO", ""),
        ("-OO", "-B", ", optimize=0"),
    ] {
        let compile = format!(
            "import py_compile; py_compile.compile('app.py', cfile='app.pyc', doraise=True{optimize})"
        );
        let mut first: Option<String> = None;
        for executable in [&py, &bin] {
            drop(success(run(
                executable,
                &["-I", "-S", compile_opt, "-c", &compile],
                &root,
            )));
            // Unlike importlib's source-cache classifier, CPython's script runner
            // ignores all flag bits and does not require end-of-file after the object.
            let mut data = std::fs::read(&path).expect("read .pyc");
            data[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
            data.extend_from_slice(b"ignored trailer");
            std::fs::write(&path, data).expect("set flags");
            let output = success(run(
                executable,
                &["-I", "-S", run_opt, "./app.pyc", "QwQ"],
                &root,
            ));
            let (startup, metadata) = output.split_once('\n').expect("startup line");
            if let Some(oracle_metadata) = &first {
                assert_eq!(metadata, oracle_metadata.as_str());
                let source = success(x2(&["-I", "-S", run_opt, "./app.py", "QwQ"], &root));
                assert_eq!(source.lines().next(), Some(startup), "startup imports");
            } else {
                first = Some(metadata.to_owned());
            }
        }
    }

    let good = std::fs::read(&path).expect("valid x2 .pyc");
    let mut bad_magic = good[..16].to_vec();
    bad_magic[0] ^= 1;
    let mut bad_code = good[..16].to_vec();
    bad_code.push(b'N');
    for (data, message) in [
        (
            &bad_magic[..],
            "RuntimeError: Bad magic number in .pyc file\n",
        ),
        (&good[..3], "EOFError: EOF read where not expected\n"),
        (&good[..15], "EOFError: EOF read where not expected\n"),
        (
            &bad_code[..],
            "RuntimeError: Bad code object in .pyc file\n",
        ),
    ] {
        std::fs::write(&path, data).expect("malformed .pyc");
        let output = x2(&["-I", "-S", "app.pyc"], &root);
        assert_eq!(output.status.code(), Some(1));
        assert_eq!(String::from_utf8_lossy(&output.stderr), message);
    }
    let _ = std::fs::remove_dir_all(&root);
}
