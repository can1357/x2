//! `cargo x capi-test` and `cargo x capi-sync`: the C API test extensions and the generated C API
//! files (`capi/README.md`).
//!
//! Both delegate to the Python tools in `capi/tools/`, which run under the pinned oracle (its
//! headers are the pristine `capi/include` and the reference build of every test extension).

use crate::process::{Failure, Profile, Warnings, build_x2, python, root, run};

/// `cargo x capi-test [NAME ...] [--gc-stress] [--gc-verify] [--driver D] [--keep-going]`.
///
/// Builds the release `x2`, checks that it exports every C API symbol, then builds each test
/// extension against `capi/include` and against the oracle's headers and compares the outputs.
pub fn test_command(args: &[String]) -> Result<(), Failure> {
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        return run(python(&root().join("capi/tools/test.py"))?.arg("--help"));
    }
    let x2 = build_x2(Profile::Release, Warnings::Allow)?;
    run(python(&root().join("capi/tools/exports.py"))?
        .arg("--verify")
        .arg(&x2))?;
    run(python(&root().join("capi/tools/test.py"))?
        .arg("--x2")
        .arg(&x2)
        .args(args))
}

/// `cargo x capi-sync [--check | --record | --force]`.
///
/// Rebuilds `capi/include` from the oracle's headers and `capi/PATCHES` (`--record` writes the
/// patches from the edited tree, `--check` only compares), then regenerates (or with `--check`
/// compares) the export lists and `crates/capi/src/exports.rs`.
pub fn sync_command(args: &[String]) -> Result<(), Failure> {
    if let Some(unknown) = args
        .iter()
        .find(|arg| !matches!(arg.as_str(), "--check" | "--record" | "--force"))
    {
        return Err(Failure::new(format!(
            "unknown capi-sync argument `{unknown}`\n\
             usage: cargo x capi-sync [--check | --record | --force]"
        )));
    }
    run(python(&root().join("capi/tools/sync.py"))?.args(args))?;
    let mut exports = python(&root().join("capi/tools/exports.py"))?;
    if args.iter().any(|arg| arg == "--check") {
        exports.arg("--check");
    }
    run(&mut exports)
}
