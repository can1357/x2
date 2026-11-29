//! Cargo integration target for the guest-language fixtures in `tests/data`.
//! A leading `// RUN: %tiers %s` (Python: `# RUN:`) registers the file with libtest;
//! `STDOUT:` comments give its expected output lines in order. See `corpus/README.md`.

#![feature(process_setsid, test)]

extern crate test;

mod support;

use std::cell::LazyCell;
use std::env;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, ErrorKind};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Output};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use test::{ShouldPanic, TestDesc, TestDescAndFn, TestFn, TestName, TestType};

/// How long one run of `x2` may take before it is killed.
const LIMIT: Duration = Duration::from_secs(30);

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
                    let status = value.parse::<u8>().ok();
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

    fn execute(&self, path: &Path) -> Result<(), String> {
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
                let mut cmd = Command::new(&x2);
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
                let ran = session::run(&mut cmd).unwrap_or_else(|e| panic!("{cmd:?}: {e}"));
                let out = &ran.output;
                let expected_exit = i32::from(self.exit.unwrap_or(0));
                let mismatch = |expected: Option<&[u8]>, got: &[u8]| {
                    expected.is_some_and(|bytes| bytes != got)
                };
                if ran.timed_out
                    || out.status.code() != Some(expected_exit)
                    || mismatch(stdout, &out.stdout)
                    || mismatch(stderr, &out.stderr)
                {
                    let got = if ran.timed_out {
                        format!("killed after {LIMIT:?}")
                    } else {
                        out.status.to_string()
                    };
                    eprintln!("{cmd:?}\nexpected exit {expected_exit}, got {got}");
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

/// One run of `x2`: what it wrote and how it ended, and whether [`LIMIT`] killed it.
struct Ran {
    output: Output,
    timed_out: bool,
}

/// Runs `x2` in a session of its own, so it never reaches the terminal. Once it exits or
/// [`LIMIT`] passes its process group gets `SIGKILL`, with whatever it left running there;
/// a process that starts a session or group of its own escapes. A `SIGINT`, `SIGTERM` or
/// `SIGHUP` ending the test process kills the groups of the runs in flight first
/// ([`kill_runs_on_signal`](session::kill_runs_on_signal)); a `SIGKILL` leaves them.
#[cfg(unix)]
mod session {
    use std::io::{self, Read};
    use std::mem;
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Output, Stdio};
    use std::sync::atomic::{AtomicI32, Ordering};
    use std::sync::mpsc::{self, RecvTimeoutError};
    use std::thread;

    use super::{LIMIT, Ran};

    /// Process groups of the runs in flight, for [`stop`]; 0 is a free slot.
    static RUNNING: [AtomicI32; 1024] = [const { AtomicI32::new(0) }; 1024];

    /// Runs `cmd` with its output captured and no stdin.
    pub fn run(cmd: &mut Command) -> io::Result<Ran> {
        let mut child = cmd
            .setsid(true)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let group = Group::new(child.id());
        let mut stdout = child.stdout.take().unwrap();
        let mut stderr = child.stderr.take().unwrap();
        let stdout = thread::spawn(move || read(&mut stdout));
        let stderr = thread::spawn(move || read(&mut stderr));
        let (exited, finished) = mpsc::channel::<()>();
        let id = group.id;
        let watchdog = thread::spawn(move || {
            let late = finished.recv_timeout(LIMIT) == Err(RecvTimeoutError::Timeout);
            if late {
                kill(id);
            }
            late
        });
        wait(child.id());
        drop(exited);
        let timed_out = watchdog.join().unwrap();
        // Before the reap: until then the group id cannot name another group.
        drop(group);
        let output = Output {
            stdout: stdout.join().unwrap()?,
            stderr: stderr.join().unwrap()?,
            status: child.wait()?,
        };
        Ok(Ran { output, timed_out })
    }

    /// Makes `SIGINT`, `SIGTERM` and `SIGHUP` kill the groups of the runs in flight before
    /// they end the test process; the runs' sessions never get those signals.
    pub fn kill_runs_on_signal() {
        let handler: extern "C" fn(libc::c_int) = stop;
        for signum in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            // SAFETY: `stop` makes only async-signal-safe calls.
            unsafe { libc::signal(signum, handler as libc::sighandler_t) };
        }
    }

    extern "C" fn stop(signum: libc::c_int) {
        for slot in &RUNNING {
            let id = slot.load(Ordering::SeqCst);
            if id != 0 {
                kill(id);
            }
        }
        // SAFETY: async-signal-safe calls; the default action ends the process.
        unsafe {
            libc::signal(signum, libc::SIG_DFL);
            libc::raise(signum);
        }
    }

    /// A run's process group, listed in [`RUNNING`] while its leader is unreaped and the id
    /// is its own; dropping it kills what is left in the group.
    struct Group {
        id: i32,
        slot: &'static AtomicI32,
    }

    impl Group {
        fn new(leader: u32) -> Self {
            let id = i32::try_from(leader).unwrap();
            let slot = RUNNING
                .iter()
                .find(|slot| {
                    slot.compare_exchange(0, id, Ordering::SeqCst, Ordering::Relaxed)
                        .is_ok()
                })
                .expect("more fixture runs at once than RUNNING has slots");
            Self { id, slot }
        }
    }

    impl Drop for Group {
        fn drop(&mut self) {
            kill(self.id);
            self.slot.store(0, Ordering::SeqCst);
        }
    }

    fn kill(group: i32) {
        // SAFETY: a plain syscall; the group's leader is an unreaped child of this process.
        unsafe { libc::killpg(group, libc::SIGKILL) };
    }

    /// Blocks until `pid` exits, leaving it unreaped.
    fn wait(pid: u32) {
        loop {
            // SAFETY: all-zero is a valid `siginfo_t`.
            let mut info: libc::siginfo_t = unsafe { mem::zeroed() };
            // SAFETY: `info` is writable for the call.
            let rc = unsafe {
                libc::waitid(
                    libc::P_PID,
                    pid,
                    &raw mut info,
                    libc::WEXITED | libc::WNOWAIT,
                )
            };
            if rc == 0 {
                return;
            }
            let error = io::Error::last_os_error();
            assert_eq!(
                error.kind(),
                io::ErrorKind::Interrupted,
                "waitid {pid}: {error}"
            );
        }
    }

    fn read(pipe: &mut impl Read) -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        pipe.read_to_end(&mut bytes)?;
        Ok(bytes)
    }
}

/// Off Unix a run has no time limit, and what it starts outlives it.
#[cfg(not(unix))]
mod session {
    use std::io;
    use std::process::Command;

    use super::Ran;

    pub fn run(cmd: &mut Command) -> io::Result<Ran> {
        Ok(Ran {
            output: cmd.output()?,
            timed_out: false,
        })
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

fn discover(root: &Path, dir: &Path, tests: &mut Vec<TestDescAndFn>) {
    for entry in fs::read_dir(dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display())) {
        let entry = entry.unwrap();
        let kind = entry.file_type().unwrap();
        let path = entry.path();
        if kind.is_dir() {
            discover(root, &path, tests);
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
            tests.push(TestDescAndFn {
                desc,
                testfn: TestFn::DynTestFn(Arc::new(move || case.execute(&path))),
            });
        }
    }
}

fn main() -> ExitCode {
    let manifest = env::var_os("CARGO_MANIFEST_DIR")
        .map_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")), PathBuf::from);
    let root = manifest.join("tests/data");
    let mut tests = Vec::new();
    discover(&root, &root, &mut tests);
    #[cfg(unix)]
    session::kill_runs_on_signal();
    assert!(!tests.is_empty(), "no fixtures under {}", root.display());
    test::test_main(
        &env::args().collect::<Vec<_>>(),
        &tests.iter().collect::<Vec<_>>(),
    )
}
