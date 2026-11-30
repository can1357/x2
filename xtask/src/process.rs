//! Child processes: cargo under a warning policy, the pinned oracle and the Python tools.

use std::env;
use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;

/// A failed command or check, carrying the message shown to the user.
#[derive(Debug)]
pub struct Failure(String);

impl Failure {
    /// A failure reporting `message`.
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// How a cargo invocation treats rustc and clippy warnings.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Warnings {
    /// The developer's normal build.
    Allow,
    /// Gates: any warning is an error (`RUSTFLAGS=-D warnings`, keeping the C API symbol export
    /// flag that `RUSTFLAGS` would otherwise drop from `.cargo/config.toml`).
    Deny,
}

/// Cargo profile of the `x2` binary under test.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Profile {
    /// `--release`, the binary every timing and corpus run uses.
    Release,
    /// The dev profile, where the bytecode verifier checks every code object.
    Debug,
    /// `--release --target x86_64-apple-darwin`: the x86-64 binary, run under Rosetta on arm64
    /// macOS.
    ReleaseX86,
    /// `--release` without incremental compilation, the binary `cargo x dist` ships.
    /// `.cargo/config.toml` turns incremental on for every profile, which stops rustc inlining
    /// small functions across crates: about 2% (interpreter) to 3% (JIT tiers) more cycles.
    Shipped,
}

impl Profile {
    /// Directory of the profile's artifacts under `target/`.
    pub const fn dir(self) -> &'static str {
        match self {
            Self::Release | Self::Shipped => "release",
            Self::Debug => "debug",
            Self::ReleaseX86 => "x86_64-apple-darwin/release",
        }
    }
}

/// Repository root: the parent of the `xtask` directory.
///
/// Read from the `CARGO_MANIFEST_DIR` that `cargo run` (the `cargo x` alias) sets when it starts
/// xtask, not the one compiled in: Cargo does not rebuild xtask when a target directory moves to
/// another checkout, and a compiled-in path would keep acting on the old one.
pub fn root() -> &'static Path {
    static ROOT: LazyLock<PathBuf> = LazyLock::new(|| {
        let manifest = env::var_os("CARGO_MANIFEST_DIR")
            .expect("CARGO_MANIFEST_DIR is unset: run xtask as `cargo x`");
        PathBuf::from(manifest)
            .parent()
            .expect("xtask lives inside the workspace")
            .to_path_buf()
    });
    &ROOT
}

/// The command line of `cmd`, with the environment it sets, for logs.
pub fn describe(cmd: &Command) -> String {
    let mut parts: Vec<String> = cmd
        .get_envs()
        .filter_map(|(key, value)| {
            value.map(|value| format!("{}={}", key.display(), value.display()))
        })
        .collect();
    parts.push(cmd.get_program().display().to_string());
    parts.extend(cmd.get_args().map(|arg| arg.display().to_string()));
    parts.join(" ")
}

/// Runs `cmd` with inherited stdio after echoing it; fails on a non-zero exit.
pub fn run(cmd: &mut Command) -> Result<(), Failure> {
    let shown = describe(cmd);
    println!("+ {shown}");
    let status = cmd
        .status()
        .map_err(|err| Failure::new(format!("cannot run `{shown}`: {err}")))?;
    if status.success() {
        Ok(())
    } else {
        Err(Failure::new(format!("`{shown}` failed ({status})")))
    }
}

/// A `cargo` command started from the repository root.
pub fn cargo(args: &[&str], warnings: Warnings) -> Command {
    let mut cmd = Command::new(env::var_os("CARGO").unwrap_or_else(|| OsString::from("cargo")));
    cmd.args(args).current_dir(root());
    if warnings == Warnings::Deny {
        cmd.env("RUSTFLAGS", "-D warnings -Zexport-executable-symbols");
    }
    cmd
}

/// Has a build of a binary that runs on other machines bind libSystem imports through the
/// umbrella (`X2_LIBSYSTEM_BINDING=umbrella`, ADR 0212) unless the caller's environment chose a
/// binding: the build script checks the sub-libraries against the build host's macOS only.
/// No effect off macOS.
pub fn distributed_libsystem_binding(cmd: &mut Command) {
    if env::var_os("X2_LIBSYSTEM_BINDING").is_none() {
        cmd.env("X2_LIBSYSTEM_BINDING", "umbrella");
    }
}

/// Builds `x2` (package `cli`) in `profile` and returns the binary's path.
pub fn build_x2(profile: Profile, warnings: Warnings) -> Result<PathBuf, Failure> {
    let mut args = vec!["build", "-p", "cli"];
    match profile {
        Profile::Release | Profile::Shipped => args.push("--release"),
        Profile::ReleaseX86 => args.extend(["--release", "--target", "x86_64-apple-darwin"]),
        Profile::Debug => {}
    }
    let mut cmd = cargo(&args, warnings);
    if profile == Profile::Shipped {
        cmd.env("CARGO_INCREMENTAL", "0");
        distributed_libsystem_binding(&mut cmd);
    }
    run(&mut cmd)?;
    let binary = root().join("target").join(profile.dir()).join("x2");
    if binary.is_file() {
        Ok(binary)
    } else {
        Err(Failure::new(format!(
            "the build did not produce {}; package `cli` must build a binary named `x2`",
            binary.display()
        )))
    }
}

static ORACLE: LazyLock<Result<PathBuf, Failure>> = LazyLock::new(locate_oracle);

/// The pinned CPython named by `corpus/ORACLE`, located with `uv python find` and version-checked.
pub fn oracle() -> Result<&'static Path, Failure> {
    match &*ORACLE {
        Ok(path) => Ok(path),
        Err(failure) => Err(Failure::new(failure.to_string())),
    }
}

fn locate_oracle() -> Result<PathBuf, Failure> {
    let pin_file = root().join("corpus/ORACLE");
    let pin = fs::read_to_string(&pin_file)
        .map_err(|err| Failure::new(format!("cannot read {}: {err}", pin_file.display())))?;
    let pin = pin.trim();
    let found = Command::new("uv")
        .args(["python", "find", pin])
        .output()
        .map_err(|err| {
            Failure::new(format!(
                "cannot run `uv python find {pin}` (is uv installed?): {err}"
            ))
        })?;
    let path = String::from_utf8_lossy(&found.stdout).trim().to_owned();
    if !found.status.success() || path.is_empty() {
        return Err(Failure::new(format!(
            "`uv python find {pin}` found no interpreter; install it with `uv python install {pin}`"
        )));
    }
    let reported = Command::new(&path)
        .args([
            "-c",
            "import sys; print('.'.join(map(str, sys.version_info[:3])))",
        ])
        .output()
        .map_err(|err| Failure::new(format!("cannot run {path}: {err}")))?;
    let version = String::from_utf8_lossy(&reported.stdout).trim().to_owned();
    if version != pin {
        return Err(Failure::new(format!(
            "{path} reports Python {version} but corpus/ORACLE pins {pin}; refusing to run"
        )));
    }
    Ok(PathBuf::from(path))
}

/// A command running `script` under the oracle from the repository root, without inherited `PYTHON*` settings.
pub fn python(script: &Path) -> Result<Command, Failure> {
    let mut cmd = Command::new(oracle()?);
    for (key, _) in env::vars_os() {
        if key.to_string_lossy().starts_with("PYTHON") {
            cmd.env_remove(key);
        }
    }
    cmd.arg(script)
        .current_dir(root())
        .env("PYTHONDONTWRITEBYTECODE", "1");
    Ok(cmd)
}

/// A command running the Python tool `corpus/tools/<name>` with `args`.
pub fn tool(name: &str, args: &[String]) -> Result<Command, Failure> {
    let mut cmd = python(&root().join("corpus/tools").join(name))?;
    cmd.args(args);
    Ok(cmd)
}
