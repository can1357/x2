//! `cargo x vectors`: run every `corpus/vectors/gen_<name>.py` under the oracle and store its stdout as
//! `corpus/vectors/out/<name>.jsonl` (docs/contracts/vectors.md).

use std::fs;
use std::path::{Path, PathBuf};
use std::thread;

use crate::process::{Failure, python, root};

/// Regenerates every vector file and removes outputs whose generator no longer exists.
pub fn regenerate() -> Result<(), Failure> {
    let dir = root().join("corpus/vectors");
    let out = dir.join("out");
    let generators = generators(&dir)?;
    if generators.is_empty() {
        return Err(Failure::new(format!(
            "no gen_*.py generators in {}",
            dir.display()
        )));
    }
    fs::create_dir_all(&out)
        .map_err(|err| Failure::new(format!("cannot create {}: {err}", out.display())))?;
    let out_dir = out.as_path();
    let results: Vec<Result<String, Failure>> = thread::scope(|scope| {
        #[expect(
            clippy::needless_collect,
            reason = "every generator must be spawned before the first join blocks"
        )]
        let handles: Vec<_> = generators
            .iter()
            .map(|(name, script)| scope.spawn(move || generate(name, script, out_dir)))
            .collect();
        handles
            .into_iter()
            .map(|handle| {
                handle
                    .join()
                    .unwrap_or_else(|_| Err(Failure::new("a generator thread panicked")))
            })
            .collect()
    });
    let mut failures = Vec::new();
    for result in results {
        match result {
            Ok(line) => println!("{line}"),
            Err(failure) => failures.push(failure.to_string()),
        }
    }
    remove_stale(out_dir, &generators)?;
    if failures.is_empty() {
        Ok(())
    } else {
        Err(Failure::new(failures.join("\n")))
    }
}

/// `(name, script)` for every `gen_<name>.py`, sorted by name.
fn generators(dir: &Path) -> Result<Vec<(String, PathBuf)>, Failure> {
    let entries = fs::read_dir(dir)
        .map_err(|err| Failure::new(format!("cannot read {}: {err}", dir.display())))?;
    let mut found = Vec::new();
    for entry in entries {
        let path = entry
            .map_err(|err| Failure::new(format!("cannot read {}: {err}", dir.display())))?
            .path();
        let name = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .and_then(|stem| stem.strip_prefix("gen_"));
        if let Some(name) = name
            && path.extension().is_some_and(|ext| ext == "py")
        {
            found.push((name.to_owned(), path.clone()));
        }
    }
    found.sort();
    Ok(found)
}

/// Runs one generator and writes its output atomically; returns a one-line report.
fn generate(name: &str, script: &Path, out: &Path) -> Result<String, Failure> {
    let output = python(script)?
        .env("PYTHONHASHSEED", "0")
        .output()
        .map_err(|err| Failure::new(format!("cannot run {}: {err}", script.display())))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let lines: Vec<&str> = stderr.lines().collect();
        let tail = lines[lines.len().saturating_sub(5)..].join("\n  ");
        return Err(Failure::new(format!(
            "{} failed ({}):\n  {tail}",
            script.display(),
            output.status,
        )));
    }
    let target = out.join(format!("{name}.jsonl"));
    let partial = out.join(format!(".{name}.jsonl.partial"));
    fs::write(&partial, &output.stdout)
        .and_then(|()| fs::rename(&partial, &target))
        .map_err(|err| Failure::new(format!("cannot write {}: {err}", target.display())))?;
    let cases = output.stdout.split(|&byte| byte == b'\n').count() - 1;
    Ok(format!("{name}: {cases} cases -> {}", target.display()))
}

/// Deletes `out/<name>.jsonl` files that no generator produces any more.
fn remove_stale(out: &Path, generators: &[(String, PathBuf)]) -> Result<(), Failure> {
    let entries = fs::read_dir(out)
        .map_err(|err| Failure::new(format!("cannot read {}: {err}", out.display())))?;
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        let stem = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or_default();
        let known = generators.iter().any(|(name, _)| name == stem);
        if path.extension().is_some_and(|ext| ext == "jsonl") && !known {
            fs::remove_file(&path)
                .map_err(|err| Failure::new(format!("cannot remove {}: {err}", path.display())))?;
            println!("removed {} (no generator)", path.display());
        }
    }
    Ok(())
}
