//! Batched differential fuzzing of both x2 front ends against one Rust evaluator.
//!
//! A child runs a batch of independent, uniquely named functions. This amortizes VM startup
//! while isolating native crashes and bounding the lifetime of the code cache. On a difference
//! we keep the exact batch and bisect it in fresh processes, retaining batch-only failures.

mod coverage;
mod kernel;

use std::fmt::{self, Display, NumBuffer};
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{self, Command, ExitStatus, Stdio};
use std::slice;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use self::coverage::{Coverage, invalid_ir};
use self::kernel::{Kernel, Selection};
use crate::process::{Failure, Profile, Warnings, build_x2, describe, oracle, root};

const TRACE_FLAG: &str = "--jit-dump=trace";

const USAGE: &str = "cargo x jitfuzz [options]
  --lang py,ts       Python, TypeScript, or both (default py,ts)
  --seed N           first case seed (default 0, subsequent seeds increment by one)
  --count N          cases per language (default 1024)
  --exhaustive       run every selected family in each loop form instead of --count;
                     in tracing modes require a native entry for every kernel
  --list             show operation groups and family names
  --family NAME      isolate one family or group (default: compose across groups)
  --coverage         measure kernel trace installs and entries in JIT-enabled modes
  --batch N          kernels per VM process (default 64; 1 isolates every kernel)
  --jobs N           parallel batches (default available CPUs, at most 8)
  --mode MODE        all (default: interp, baseline, jit, tiers) or one of those modes
                     stress: seeded JIT, baseline and deoptimization stress runs
                     gc: collect on each allocation (use small batches)
                     oracle: check the evaluator against CPython and Bun instead of x2
  --x2 PATH          use an existing x2 binary instead of building release
  --timeout N        seconds per batch and mode (default 10)
  --gen SEED         print one program; select a single --lang py or ts";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Language {
    Py,
    Ts,
}

impl Language {
    const fn extension(self) -> &'static str {
        match self {
            Self::Py => "py",
            Self::Ts => "ts",
        }
    }
}

struct Mode {
    name: &'static str,
    flags: &'static [&'static str],
}

const MODES: [Mode; 4] = [
    Mode {
        name: "interp",
        flags: &["--jit=off", "--baseline=off"],
    },
    Mode {
        name: "baseline",
        flags: &["--jit=off", "--baseline=always"],
    },
    Mode {
        name: "jit",
        flags: &["--jit=on", "--baseline=off", "--jit-hotloop=3"],
    },
    Mode {
        name: "tiers",
        flags: &["--jit=on", "--baseline=on", "--jit-hotloop=3"],
    },
];
const STRESS: [Mode; 3] = [
    Mode {
        name: "jit-stress",
        flags: &["--jit=on", "--jit-stress", "--baseline=off"],
    },
    Mode {
        name: "baseline-stress",
        flags: &["--jit=off", "--baseline=always", "--baseline-stress"],
    },
    Mode {
        name: "deopt-stress",
        flags: &[
            "--jit=on",
            "--baseline=on",
            "--jit-hotloop=3",
            "--deopt-stress",
        ],
    },
];
const GC: Mode = Mode {
    name: "gc",
    flags: &[
        "--jit=on",
        "--baseline=off",
        "--jit-hotloop=3",
        "--gc-stress",
    ],
};
const REFERENCE: Mode = Mode {
    name: "oracle",
    flags: &[],
};

impl Mode {
    fn tracing(&self) -> bool {
        self.flags.contains(&"--jit=on")
    }
}

struct Options {
    languages: &'static [Language],
    selection: Selection,
    coverage: bool,
    modes: &'static [Mode],
    seed: u64,
    count: usize,
    batch: usize,
    jobs: usize,
    timeout: Duration,
    x2: Option<PathBuf>,
    generate: Option<u64>,
}

impl Options {
    fn parse(args: &[String]) -> Result<Self, Failure> {
        let mut options = Self {
            languages: &[Language::Py, Language::Ts],
            selection: Selection::ALL,
            coverage: false,
            modes: &MODES,
            seed: 0,
            count: 0,
            batch: 64,
            jobs: thread::available_parallelism().map_or(1, |n| n.get().min(8)),
            timeout: Duration::from_secs(10),
            x2: None,
            generate: None,
        };
        let mut exhaustive = false;
        let mut args = args.iter().map(String::as_str);
        while let Some(arg) = args.next() {
            if arg == "--exhaustive" {
                exhaustive = true;
                continue;
            }
            if arg == "--coverage" {
                options.coverage = true;
                continue;
            }
            let (flag, value) = match arg.split_once('=') {
                Some(pair) => pair,
                None => (
                    arg,
                    args.next()
                        .ok_or_else(|| Failure::new(format!("missing value for {arg}")))?,
                ),
            };
            let invalid = || Failure::new(format!("invalid {flag} value: {value}\n{USAGE}"));
            let positive = || {
                value
                    .parse::<usize>()
                    .ok()
                    .filter(|n| *n > 0)
                    .ok_or_else(invalid)
            };
            match flag {
                "--lang" => {
                    options.languages = match value {
                        "py" => &[Language::Py],
                        "ts" => &[Language::Ts],
                        "py,ts" | "ts,py" => &[Language::Py, Language::Ts],
                        _ => return Err(invalid()),
                    }
                }
                "--mode" => {
                    options.modes = match value {
                        "all" => &MODES,
                        "oracle" => &[REFERENCE],
                        "stress" => &STRESS,
                        "gc" => &[GC],
                        _ => MODES
                            .iter()
                            .find(|mode| mode.name == value)
                            .map(slice::from_ref)
                            .ok_or_else(invalid)?,
                    }
                }
                "--family" => {
                    options.selection = Selection::named(value).ok_or_else(|| {
                        Failure::new(format!(
                            "unknown family {value:?}; see cargo x jitfuzz --list"
                        ))
                    })?;
                }
                "--x2" => options.x2 = Some(root().join(value)),
                "--count" => options.count = positive()?,
                "--batch" => options.batch = positive()?,
                "--jobs" => options.jobs = positive()?,
                "--timeout" => options.timeout = Duration::from_secs(positive()? as u64),
                "--seed" => options.seed = value.parse().map_err(|_| invalid())?,
                "--gen" => options.generate = Some(value.parse().map_err(|_| invalid())?),
                _ => return Err(Failure::new(format!("unknown option {flag}\n{USAGE}"))),
            }
        }
        let traces = options.modes.iter().any(Mode::tracing);
        if options.coverage && !traces {
            return Err(Failure::new("--coverage requires a tracing JIT mode"));
        }
        if exhaustive {
            if options.count != 0 {
                return Err(Failure::new(
                    "--exhaustive sets the case count; omit --count",
                ));
            }
            options.count = options.selection.exhaust(options.seed);
            options.coverage |= traces;
            if options
                .generate
                .is_some_and(|seed| seed.wrapping_sub(options.seed) >= options.count as u64)
            {
                return Err(Failure::new(
                    "--gen seed outside exhaustive sweep; use the original --seed and --family",
                ));
            }
        } else if options.count == 0 {
            options.count = 1024;
        }
        Ok(options)
    }
}

/// One batch, identified by its contiguous range of seeds. Wrapping includes the full u64 space.
#[derive(Clone, Copy)]
struct Batch {
    seed: u64,
    count: usize,
    selection: Selection,
}

impl Batch {
    fn kernels(self) -> impl Iterator<Item = Kernel> {
        (0..self.count).map(move |i| Kernel::new(self.seed.wrapping_add(i as u64), self.selection))
    }

    const fn halves(self) -> [Self; 2] {
        let mid = self.count / 2;
        [
            Self { count: mid, ..self },
            Self {
                seed: self.seed.wrapping_add(mid as u64),
                count: self.count - mid,
                ..self
            },
        ]
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Difference {
    Output,
    InvalidIr,
    Exit(ExitStatus),
    Timeout,
}

impl Display for Difference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Output => f.write_str("wrong output"),
            Self::InvalidIr => f.write_str("invalid JIT IR"),
            Self::Exit(status) => status.fmt(f),
            Self::Timeout => f.write_str("timeout"),
        }
    }
}

/// A worker reuses its source, reference and output buffers and scratch paths across batches.
struct Worker {
    dir: PathBuf,
    expected: String,
    source: [String; 2],
    stdout: Vec<u8>,
    trace: String,
    timeout: Duration,
}

impl Worker {
    fn new(dir: PathBuf, timeout: Duration) -> io::Result<Self> {
        fs::create_dir(&dir)?;
        Ok(Self {
            dir,
            expected: String::new(),
            source: [const { String::new() }; 2],
            stdout: Vec::new(),
            trace: String::new(),
            timeout,
        })
    }

    fn path(&self, lang: Language) -> PathBuf {
        self.dir.join("batch").with_extension(lang.extension())
    }

    fn write_batch(&mut self, batch: Batch, languages: &[Language]) -> io::Result<()> {
        self.expected.clear();
        for source in &mut self.source {
            source.clear();
        }
        for kernel in batch.kernels() {
            kernel.expected(&mut self.expected);
            for &lang in languages {
                kernel.emit(lang, &mut self.source[lang as usize]);
            }
        }
        for &lang in languages {
            fs::write(self.path(lang), &self.source[lang as usize])?;
        }
        Ok(())
    }

    fn run(&mut self, cmd: &mut Command) -> io::Result<Option<Difference>> {
        // Files cannot fill a pipe and deadlock the timeout, even on a large crash report.
        let stdout = self.dir.join("stdout");
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(File::create(&stdout)?)
            .stderr(File::create(self.dir.join("stderr"))?)
            .spawn()
            .map_err(|err| io::Error::new(err.kind(), format!("{}: {err}", describe(cmd))))?;
        let start = Instant::now();
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if start.elapsed() >= self.timeout {
                child.kill()?;
                child.wait()?;
                return Ok(Some(Difference::Timeout));
            }
            thread::sleep(Duration::from_millis(1));
        };
        if !status.success() {
            return Ok(Some(Difference::Exit(status)));
        }
        self.stdout.clear();
        File::open(stdout)?.read_to_end(&mut self.stdout)?;
        if self.stdout != self.expected.as_bytes() {
            return Ok(Some(Difference::Output));
        }
        // A rejected recording falls back to the interpreter and can still print the
        // right answer. Check during bisection too, with exactly the original command.
        if cmd.get_args().any(|arg| arg == TRACE_FLAG) {
            self.trace.clear();
            File::open(self.dir.join("stderr"))?.read_to_string(&mut self.trace)?;
            if invalid_ir(&self.trace).is_some() {
                return Ok(Some(Difference::InvalidIr));
            }
        }
        Ok(None)
    }

    fn save(
        &self,
        dir: &Path,
        path: &Path,
        batch: Batch,
        cmd: &Command,
        diff: Difference,
    ) -> io::Result<()> {
        fs::create_dir(dir)?;
        let file = dir.join(path.file_name().unwrap());
        fs::copy(path, &file)?;
        for stream in ["stdout", "stderr"] {
            fs::copy(self.dir.join(stream), dir.join(stream))?;
        }
        fs::write(dir.join("expected"), &self.expected)?;
        if diff == Difference::InvalidIr
            && let Some(error) = invalid_ir(&self.trace)
        {
            eprintln!("  {error}");
        }
        if diff == Difference::Output {
            let mut actual = self.stdout.split_inclusive(|&byte| byte == b'\n');
            for expected in self.expected.split_inclusive('\n') {
                let got = actual.next().unwrap_or_default();
                if got != expected.as_bytes() {
                    eprintln!(
                        "  expected {expected:?}, got {:?}",
                        String::from_utf8_lossy(got)
                    );
                    break;
                }
            }
        }
        let replay =
            describe(cmd).replace(path.to_string_lossy().as_ref(), &file.to_string_lossy());
        fs::write(
            dir.join("replay.txt"),
            format!(
                "{diff}; seed={} count={} timeout={}s\n{replay}\n",
                batch.seed,
                batch.count,
                self.timeout.as_secs()
            ),
        )?;
        eprintln!(
            "{diff}; seed={} count={}\n  replay: {replay}\n  evidence: {}",
            batch.seed,
            batch.count,
            dir.display()
        );
        Ok(())
    }

    /// Keep a smaller batch only when it fails in the same way. Some bugs need earlier kernels.
    fn isolate(
        &mut self,
        mut batch: Batch,
        lang: Language,
        cmd: &mut Command,
        diff: Difference,
        path: &Path,
    ) -> io::Result<()> {
        let findings = self.dir.with_extension("finding");
        fs::create_dir(&findings)?;
        self.save(&findings.join("original"), path, batch, cmd, diff)?;
        if diff == Difference::Timeout {
            return Ok(());
        }
        let original = batch;
        'bisect: while batch.count > 1 {
            for half in batch.halves() {
                self.write_batch(half, &[lang])?;
                if self.run(cmd)? == Some(diff) {
                    batch = half;
                    continue 'bisect;
                }
            }
            break;
        }
        if batch.count < original.count {
            self.write_batch(batch, &[lang])?;
            if self.run(cmd)? == Some(diff) {
                self.save(&findings.join("reduced"), path, batch, cmd, diff)?;
            }
        }
        Ok(())
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn worker(options: &Options, next: &AtomicUsize, dir: PathBuf) -> io::Result<Coverage> {
    let mut worker = Worker::new(dir, options.timeout)?;
    let mut coverage = Coverage::default();
    let batches = options.count.div_ceil(options.batch);
    loop {
        let index = next.fetch_add(1, Ordering::Relaxed);
        if index >= batches {
            return Ok(coverage);
        }
        let offset = index * options.batch;
        let batch = Batch {
            seed: options.seed.wrapping_add(offset as u64),
            count: options.batch.min(options.count - offset),
            selection: options.selection,
        };
        worker.write_batch(batch, options.languages)?;
        for &lang in options.languages {
            let path = worker.path(lang);
            let binary = match (&options.x2, lang) {
                (Some(x2), _) => x2.as_path(),
                (None, Language::Py) => {
                    oracle().map_err(|err| io::Error::other(err.to_string()))?
                }
                (None, Language::Ts) => Path::new("bun"),
            };
            for mode in options.modes {
                let mut cmd = Command::new(binary);
                cmd.current_dir(root())
                    .args(mode.flags)
                    .env("PYTHONHASHSEED", "0")
                    .env("PYTHONDONTWRITEBYTECODE", "1")
                    .env("X2_CODE_CACHE", "0")
                    .env("X2_JIT_VERIFY", "1");
                if mode.name.ends_with("-stress") {
                    let seed = batch.seed.wrapping_add(0x9e3779b97f4a7c15).max(1);
                    cmd.arg(format!("--deopt-seed={seed}"));
                    if mode.name == "jit-stress" {
                        cmd.env(
                            "X2_JIT_STRESS_SEED",
                            seed.format_into(&mut NumBuffer::new()),
                        );
                    }
                }
                let observe = options.coverage && mode.tracing();
                if observe {
                    cmd.arg(TRACE_FLAG);
                }
                cmd.arg(&path);
                if let Some(diff) = worker.run(&mut cmd)? {
                    next.store(batches, Ordering::Relaxed);
                    worker.isolate(batch, lang, &mut cmd, diff, &path)?;
                    return Err(io::Error::other(format!(
                        "{} {}: {diff}",
                        lang.extension(),
                        mode.name
                    )));
                }
                if observe {
                    coverage.record(&worker.trace, batch, lang, mode);
                }
            }
        }
    }
}

fn failed(err: io::Error) -> Failure {
    Failure::new(format!("jitfuzz: {err}"))
}

/// Generate a single reproducer or run the requested cases, stopping on a divergence.
pub fn run_command(args: &[String]) -> Result<(), Failure> {
    if args
        .iter()
        .any(|arg| matches!(arg.as_str(), "-h" | "--help"))
    {
        println!("{USAGE}");
        return Ok(());
    }
    if args.iter().any(|arg| arg == "--list") {
        Selection::list();
        return Ok(());
    }
    let mut options = Options::parse(args)?;
    if let Some(seed) = options.generate {
        let &[lang] = options.languages else {
            return Err(Failure::new("--gen needs --lang py or --lang ts"));
        };
        let mut source = String::new();
        Kernel::new(seed, options.selection).emit(lang, &mut source);
        print!("{source}");
        return Ok(());
    }
    if options.modes[0].name == "oracle" {
        if options.x2.is_some() {
            return Err(Failure::new("--mode oracle does not run --x2"));
        }
    } else if options.x2.is_none() {
        options.x2 = Some(build_x2(Profile::Release, Warnings::Allow)?);
    }
    let jobs = options.jobs.min(options.count.div_ceil(options.batch));
    let next = AtomicUsize::new(0);
    let parent = root().join("target/jitfuzz");
    fs::create_dir_all(&parent).map_err(failed)?;
    let id = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let start = Instant::now();
    let mut coverage = Coverage::default();
    thread::scope(|scope| {
        let handles: Vec<_> = (0..jobs)
            .map(|job| {
                let dir = parent.join(format!("{}-{id}-{job}", process::id()));
                scope.spawn(|| worker(&options, &next, dir))
            })
            .collect();
        for handle in handles {
            coverage.merge(handle.join().unwrap().map_err(failed)?);
        }
        Ok(())
    })?;
    let elapsed = start.elapsed().as_secs_f64();
    coverage.report(options.selection.len())?;
    let programs = options.count * options.languages.len();
    let checks = programs * options.modes.len();
    println!(
        "jitfuzz: {programs} programs, {checks} checks passed in {elapsed:.3}s ({:.0} programs/s, {jobs} workers, batch {})",
        programs as f64 / elapsed,
        options.batch
    );
    Ok(())
}
