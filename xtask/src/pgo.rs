//! `cargo x pgo`: the profile-guided optimised `x2` (bench/README.md, "Profile-guided builds").
//!
//! 1. Builds `x2` instrumented (`-Cprofile-generate`) in Cargo profile `pgo-gen`.
//! 2. Runs the training workload `corpus/tools/pgo_train.py` with it; each process adds its
//!    counts to `target/pgo-data/raw/`, emptied first.
//! 3. Merges the counts with an `llvm-profdata` of rustc's LLVM major version (the profile
//!    format follows it).
//! 4. Builds `x2` in Cargo profile `pgo` with `-Cprofile-use`: `target/<host>/pgo/x2`.
//!
//! Both builds pass `--target <host>`, so `RUSTFLAGS` reach the target's crates only, not build
//! scripts or proc macros, and run without incremental compilation, which `.cargo/config.toml`
//! turns on for every profile and which would split each crate into its own codegen units in
//! place of the profiles' one. The merged profile's file name carries a digest of its content:
//! Cargo does not track a `-Cprofile-use` file, but it rebuilds when `RUSTFLAGS` change, and so
//! does a compiler cache keyed on the command line. Nothing else reads the profile: `cargo build
//! --release` never depends on it.

use std::env;
use std::fs;
use std::hash::{DefaultHasher, Hasher};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use crate::process::{Failure, Warnings, cargo, distributed_libsystem_binding, root, run, tool};

const USAGE: &str = "usage: cargo x pgo";

/// `cargo x pgo`.
pub fn run_command(args: &[String]) -> Result<(), Failure> {
    match args {
        [] => build().map(drop),
        [help] if help == "--help" || help == "-h" => {
            println!("{USAGE}");
            Ok(())
        }
        _ => Err(Failure::new(USAGE)),
    }
}

/// Trains and builds the profile-guided `x2`; returns the binary's path.
pub fn build() -> Result<PathBuf, Failure> {
    let start = Instant::now();
    let (host, llvm) = rustc_version()?;
    let profdata = llvm_profdata(&host, &llvm)?;
    let data = root().join("target").join("pgo-data");
    let raw = data.join("raw");
    if raw.exists() {
        fs::remove_dir_all(&raw).map_err(|err| io_failure("remove", &raw, &err))?;
    }
    fs::create_dir_all(&raw).map_err(|err| io_failure("create", &raw, &err))?;

    let instrumented = cargo_build(
        &host,
        "pgo-gen",
        &format!("-Cprofile-generate={}", raw.display()),
    )?;
    let mut train = tool(
        "pgo_train.py",
        &["--x2".to_owned(), instrumented.display().to_string()],
    )?;
    // Each process then writes where `-Cprofile-generate` says.
    train.env_remove("LLVM_PROFILE_FILE");
    run(&mut train)?;

    let merged = data.join("x2.profdata");
    let mut merge = Command::new(&profdata);
    merge.arg("merge").arg("-o").arg(&merged).arg(&raw);
    run(&mut merge)?;
    let profile = digest_named(&data, &merged)?;

    let binary = cargo_build(
        &host,
        "pgo",
        &format!("-Cprofile-use={}", profile.display()),
    )?;
    println!(
        "{} built in {:.0} s",
        binary.strip_prefix(root()).unwrap_or(&binary).display(),
        start.elapsed().as_secs_f64()
    );
    Ok(binary)
}

/// Builds `x2` for `host` in Cargo profile `profile` with `flag` added to `RUSTFLAGS`.
fn cargo_build(host: &str, profile: &str, flag: &str) -> Result<PathBuf, Failure> {
    let mut cmd = cargo(
        &["build", "-p", "cli", "--target", host, "--profile", profile],
        Warnings::Allow,
    );
    let mut flags = env::var("RUSTFLAGS").unwrap_or_default();
    if !flags.is_empty() {
        flags.push(' ');
    }
    flags.push_str(flag);
    cmd.env("RUSTFLAGS", flags).env("CARGO_INCREMENTAL", "0");
    distributed_libsystem_binding(&mut cmd);
    run(&mut cmd)?;
    Ok(root().join("target").join(host).join(profile).join("x2"))
}

/// Renames `merged` to `x2-<digest of its content>.profdata` in `data`, removing older profiles.
fn digest_named(data: &Path, merged: &Path) -> Result<PathBuf, Failure> {
    let bytes = fs::read(merged).map_err(|err| io_failure("read", merged, &err))?;
    let mut hasher = DefaultHasher::new();
    hasher.write(&bytes);
    let named = data.join(format!("x2-{:016x}.profdata", hasher.finish()));
    for entry in fs::read_dir(data).map_err(|err| io_failure("list", data, &err))? {
        let path = entry.map_err(|err| io_failure("list", data, &err))?.path();
        if path.extension().is_some_and(|ext| ext == "profdata") && path != merged {
            fs::remove_file(&path).map_err(|err| io_failure("remove", &path, &err))?;
        }
    }
    fs::rename(merged, &named).map_err(|err| io_failure("rename", merged, &err))?;
    Ok(named)
}

/// The host triple and the LLVM major version of the pinned rustc (`rustc -vV`).
fn rustc_version() -> Result<(String, String), Failure> {
    let output = rustc()
        .arg("-vV")
        .output()
        .map_err(|err| Failure::new(format!("cannot run rustc -vV: {err}")))?;
    let text = String::from_utf8_lossy(&output.stdout);
    let field = |name: &str| text.lines().find_map(|line| line.strip_prefix(name));
    let host = field("host: ").ok_or_else(|| Failure::new("rustc -vV reported no host"))?;
    let llvm = field("LLVM version: ")
        .and_then(|version| version.split('.').next())
        .ok_or_else(|| Failure::new("rustc -vV reported no LLVM version"))?;
    Ok((host.to_owned(), llvm.to_owned()))
}

/// An `llvm-profdata` of rustc's LLVM major version `llvm`: `$LLVM_PROFDATA`, else the pinned
/// toolchain's (rustup's `llvm-tools` component), else the one on `PATH`.
fn llvm_profdata(host: &str, llvm: &str) -> Result<PathBuf, Failure> {
    let candidate = if let Some(path) = env::var_os("LLVM_PROFDATA") {
        PathBuf::from(path)
    } else {
        let output = rustc()
            .args(["--print", "sysroot"])
            .output()
            .map_err(|err| Failure::new(format!("cannot run rustc --print sysroot: {err}")))?;
        let sysroot = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
        let component = sysroot
            .join("lib/rustlib")
            .join(host)
            .join("bin/llvm-profdata");
        if component.is_file() {
            component
        } else {
            PathBuf::from("llvm-profdata")
        }
    };
    let version = Command::new(&candidate)
        .arg("--version")
        .output()
        .ok()
        .and_then(|output| {
            let text = String::from_utf8_lossy(&output.stdout).into_owned();
            let at = text.find("LLVM version ")? + "LLVM version ".len();
            text[at..].split('.').next().map(str::to_owned)
        });
    match version {
        Some(version) if version == llvm => Ok(candidate),
        found => Err(Failure::new(format!(
            "no llvm-profdata of LLVM {llvm}, rustc's (found {}: {}); install rustup's with \
             `rustup component add llvm-tools` or name one in LLVM_PROFDATA",
            candidate.display(),
            found.map_or_else(
                || "cannot run it".to_owned(),
                |version| format!("LLVM {version}")
            ),
        ))),
    }
}

/// `rustc` as Cargo runs it, started from the repository root so the pinned toolchain applies.
fn rustc() -> Command {
    let mut cmd = Command::new(env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()));
    cmd.current_dir(root());
    cmd
}

fn io_failure(action: &str, path: &Path, err: &io::Error) -> Failure {
    Failure::new(format!("cannot {action} {}: {err}", path.display()))
}
