//! Cargo integration target for the guest-language fixtures in `tests/data`.
//! A leading `// RUN: %tiers %s` (Python: `# RUN:`) registers the file with libtest;
//! `STDOUT:` comments give its expected output lines in order. See `corpus/README.md`.

#![feature(test)]

extern crate test;

mod support;

use std::cell::LazyCell;
use std::env;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, ErrorKind};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use test::{ShouldPanic, TestDesc, TestDescAndFn, TestFn, TestName, TestType};

const TIERS: [&[&str]; 3] = [
    &["--jit=off", "--baseline=off"],
    &["--jit=off", "--baseline=always"],
    &["--jit=on", "--jit-hotloop=4"],
];

#[derive(Default)]
struct Case {
    runs: Vec<String>,
    stdout: Option<String>,
    stdout_file: Option<String>,
    stderr: Option<String>,
    exit: Option<u8>,
    env: Vec<(String, String)>,
    unset: Vec<String>,
    cwd: Option<String>,
    only: Option<String>,
    ignore: Option<String>,
}

impl Case {
    fn read(path: &Path) -> Option<Self> {
        let prefix = match path.extension()?.to_str()? {
            "js" | "mjs" | "ts" => "//",
            "py" | "test" => "#",
            _ => return None,
        };
        let mut case = Self::default();
        let mut directives = false;
        let mut header = true;
        let file = File::open(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        for (i, line) in BufReader::new(file).lines().enumerate() {
            let line = line.unwrap_or_else(|e| panic!("{}:{}: {e}", path.display(), i + 1));
            let line = line.trim_start();
            if line.is_empty() || (i == 0 && line.starts_with("#!")) {
                continue;
            }
            let Some(comment) = line.strip_prefix(prefix) else {
                if case.runs.is_empty() {
                    break;
                }
                header = false;
                continue;
            };
            let comment = comment.trim_start();
            if let Some(value) = comment.strip_prefix("STDOUT:") {
                directives = true;
                let stdout = case.stdout.get_or_insert_default();
                stdout.push_str(value.strip_prefix(' ').unwrap_or(value));
                stdout.push('\n');
                continue;
            }
            if !header {
                continue;
            }
            let Some((key, value)) = comment.split_once(':') else {
                continue;
            };
            if !key.bytes().all(|c| c.is_ascii_uppercase() || c == b'-')
                || key.is_empty()
                || matches!(key, "TODO" | "NOTE")
            {
                continue;
            }
            directives = true;
            let value = value.trim();
            let invalid = || -> ! {
                panic!(
                    "{}:{}: invalid or duplicate {key}: {value}",
                    path.display(),
                    i + 1
                )
            };
            if value.is_empty() {
                invalid();
            }
            let slot = match key {
                "STDOUT-FILE" => &mut case.stdout_file,
                "STDERR" => &mut case.stderr,
                "CWD" => &mut case.cwd,
                "ONLY" => &mut case.only,
                "IGNORE" => &mut case.ignore,
                "RUN" => {
                    case.runs.push(value.to_owned());
                    continue;
                }
                "ENV" => {
                    let (name, val) = value.split_once('=').unwrap_or_else(|| invalid());
                    if name.is_empty() || name.contains(char::is_whitespace) {
                        invalid();
                    }
                    case.env.push((name.to_owned(), val.to_owned()));
                    continue;
                }
                "UNSET" => {
                    case.unset
                        .extend(value.split_ascii_whitespace().map(str::to_owned));
                    continue;
                }
                "EXIT" => {
                    // timeout.py reserves 124 and up for runner failures and signals.
                    let status = value.parse::<u8>().ok().filter(|&n| n < 124);
                    if status.is_none() || case.exit.is_some() {
                        invalid();
                    }
                    case.exit = status;
                    continue;
                }
                _ => panic!(
                    "{}:{}: unknown fixture directive {key}",
                    path.display(),
                    i + 1
                ),
            };
            if slot.replace(value.to_owned()).is_some() {
                invalid();
            }
        }
        if case.runs.is_empty() {
            assert!(
                !directives && path.extension().is_none_or(|ext| ext != "test"),
                "{}: missing RUN",
                path.display()
            );
            return None;
        }
        assert!(
            case.stdout.is_none() || case.stdout_file.is_none(),
            "{}: use either STDOUT or STDOUT-FILE, not both",
            path.display()
        );
        Some(case)
    }

    fn execute(&self, path: &Path, manifest: &Path) -> Result<(), String> {
        let dir = path.parent().unwrap();
        let expected = |name: &String| {
            let golden = dir.join(name);
            fs::read(&golden).unwrap_or_else(|e| panic!("{}: {e}", golden.display()))
        };
        let stdout_file = self.stdout_file.as_ref().map(expected);
        let stdout = self
            .stdout
            .as_ref()
            .map(String::as_bytes)
            .or(stdout_file.as_deref());
        let stderr_file = self.stderr.as_ref().map(expected);
        let stderr = stderr_file.as_deref();
        let x2 = support::x2();
        for run in &self.runs {
            let mut words = run.split_ascii_whitespace().peekable();
            let tiers: &[&[&str]] = if words.next_if_eq(&"%tiers").is_some() {
                &TIERS
            } else {
                &[&[]]
            };
            for flags in tiers {
                let scratch = LazyCell::new(Scratch::new);
                let expand = |word: &str| {
                    let mut result = OsString::new();
                    let mut rest = word;
                    while let Some((before, after)) = rest.split_once('%') {
                        result.push(before);
                        match after.as_bytes().first() {
                            Some(b's') => result.push(path),
                            Some(b'S') => result.push(dir),
                            Some(b't') => result.push(&scratch.0),
                            _ => {
                                result.push("%");
                                rest = after;
                                continue;
                            }
                        }
                        rest = &after[1..];
                    }
                    result.push(rest);
                    result
                };
                #[cfg(unix)]
                let mut cmd = {
                    let mut cmd = Command::new(manifest.join("../../tools/timeout.py"));
                    cmd.arg("30").arg(&x2);
                    cmd
                };
                #[cfg(not(unix))]
                let mut cmd = {
                    let _ = manifest;
                    Command::new(&x2)
                };
                cmd.args(*flags)
                    .args(words.clone().map(expand))
                    .current_dir(dir);
                if let Some(cwd) = &self.cwd {
                    cmd.current_dir(dir.join(expand(cwd)));
                }
                cmd.env("PYTHONHASHSEED", "0")
                    .env("PYTHONDONTWRITEBYTECODE", "1");
                for name in &self.unset {
                    cmd.env_remove(name);
                }
                for (name, value) in &self.env {
                    cmd.env(name, expand(value));
                }
                let out = cmd.output().unwrap_or_else(|e| panic!("{cmd:?}: {e}"));
                let expected_exit = i32::from(self.exit.unwrap_or(0));
                let mismatch = |expected: Option<&[u8]>, got: &[u8]| {
                    expected.is_some_and(|bytes| bytes != got)
                };
                if out.status.code() != Some(expected_exit)
                    || mismatch(stdout, &out.stdout)
                    || mismatch(stderr, &out.stderr)
                {
                    eprintln!("{cmd:?}\nexpected exit {expected_exit}, got {}", out.status);
                    for (name, actual, expected) in [
                        ("stdout", out.stdout.as_slice(), stdout),
                        ("stderr", out.stderr.as_slice(), stderr),
                    ] {
                        if let Some(bytes) = expected
                            && bytes != actual
                        {
                            let offset =
                                bytes.iter().zip(actual).take_while(|(a, b)| a == b).count();
                            eprintln!(
                                "--- expected {name} (first difference at byte {offset})\n{}",
                                String::from_utf8_lossy(bytes)
                            );
                        }
                        eprintln!("--- {name}\n{}", String::from_utf8_lossy(actual));
                    }
                    return Err(format!("{}: RUN: {run}", path.display()));
                }
            }
        }
        Ok(())
    }
}

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        loop {
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = env::temp_dir().join(format!("x2-fixture-{}-{n}", std::process::id()));
            match fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(e) if e.kind() == ErrorKind::AlreadyExists => (),
                Err(e) => panic!("{}: {e}", path.display()),
            }
        }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn discover(manifest: &Path, root: &Path, dir: &Path, tests: &mut Vec<TestDescAndFn>) {
    for entry in fs::read_dir(dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display())) {
        let entry = entry.unwrap();
        let kind = entry.file_type().unwrap();
        let path = entry.path();
        if kind.is_dir() {
            discover(manifest, root, &path, tests);
        } else if kind.is_file()
            && let Some(mut case) = Case::read(&path)
        {
            if case.only.as_ref().is_some_and(|os| {
                !os.split_ascii_whitespace().any(|s| {
                    s == env::consts::OS
                        || (s == "native-unix" && cfg!(all(unix, not(target_os = "emscripten"))))
                })
            }) {
                continue;
            }
            let name = path
                .strip_prefix(root)
                .unwrap()
                .to_str()
                .unwrap()
                .replace(std::path::MAIN_SEPARATOR, "/");
            // libtest retains source locations and ignore reasons for the life of the test process.
            let source_file = name.leak();
            let desc = TestDesc {
                name: TestName::StaticTestName(source_file),
                ignore: case.ignore.is_some(),
                ignore_message: case.ignore.take().map(|reason| &*reason.leak()),
                source_file,
                start_line: 1,
                start_col: 1,
                end_line: 1,
                end_col: 1,
                should_panic: ShouldPanic::No,
                compile_fail: false,
                no_run: false,
                test_type: TestType::IntegrationTest,
            };
            let manifest = manifest.to_owned();
            tests.push(TestDescAndFn {
                desc,
                testfn: TestFn::DynTestFn(Arc::new(move || case.execute(&path, &manifest))),
            });
        }
    }
}

fn main() -> ExitCode {
    let manifest = env::var_os("CARGO_MANIFEST_DIR")
        .map_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")), PathBuf::from);
    let root = manifest.join("tests/data");
    let mut tests = Vec::new();
    discover(&manifest, &root, &root, &mut tests);
    assert!(!tests.is_empty(), "no fixtures under {}", root.display());
    test::test_main(
        &env::args().collect::<Vec<_>>(),
        &tests.iter().collect::<Vec<_>>(),
    )
}
