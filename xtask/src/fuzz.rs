//! Differential grammar fuzzing against the pinned oracle, including the Gate 3 campaign.

use std::path::Path;

use crate::interpreter_tool;
use crate::process::{Failure, run, tool};

/// Builds release `x2` when needed and forwards the command line to the Python fuzzer.
pub fn run_command(args: &[String]) -> Result<(), Failure> {
    interpreter_tool("fuzz.py", args)
}

/// Runs 10,000 deterministic programs, 1,000 per level 1–5 and dispatch driver.
pub fn gate(x2: &Path) -> Result<(), Failure> {
    for (driver, seed_base) in [("match", 0), ("threaded", 5)] {
        for level in 1..=5 {
            let args = [
                "--count=1000".to_owned(),
                format!("--level={level}"),
                format!("--seed={}", seed_base + level),
                format!("--driver={driver}"),
                format!("--x2={}", x2.display()),
            ];
            run(&mut tool("fuzz.py", &args)?)?;
        }
    }
    Ok(())
}
