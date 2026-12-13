//! `cargo x <command>`: x2's workspace automation.
//!
//! Commands that run the interpreter build `x2` first. The Python tools in `corpus/tools/`
//! run under the pinned oracle named by `corpus/ORACLE`.

mod asm;
#[path = "../../crates/vm/bootstrap_digest.rs"]
mod bootstrap_digest;
mod capi;
mod dist;
mod fuzz;
mod gate;
mod jitfuzz;
mod pgo;
mod process;
mod vectors;

use std::env;
use std::process::ExitCode;

use crate::process::{Failure, Profile, Warnings, build_x2, run, tool};

const USAGE: &str = "usage: cargo x <command> [args]

  gate <N>                        gate N (0-14), then every earlier gate
  corpus [tier|path ...] [flags]  program tests against their blessed expectations; flags:
                                  --impl=x2|oracle --driver=match|threaded --gc-stress --no-quicken
                                  --deopt-stress --step-reenter --features=a,b --strict
                                  --mode=interp|baseline|jit|tiers|default (default interp: the
                                  interpreter alone) --jit=on|off --jit-stress --baseline=off|on|always
  t0 [kind ...]                   front-end dumps (tokens, ast, ast-pos, sym) against the oracle
  bless [tier|path ...]           lint, run three times under the oracle, write the .out files
  lint [tier|path ...]            lint program tests
  status                          print the pass-count table and benchmark line from
                                  corpus/summaries.jsonl and bench/history.jsonl
  vectors                         regenerate corpus/vectors/out/*.jsonl with the oracle
  import-probe [flags]            import every top-level stdlib module in x2; fails on any failure
                                  not listed in corpus/import_probe.xfail
  cpython-suite [module ...] [flags]  CPython's Lib/test at the pinned version under the oracle and
                                  x2 (--modes=default,interp[,noleaves]), compared by test ID; fails
                                  on a difference not listed in corpus/cpython_suite/<module>.remainder
  bun-compat [namespace ...] [flags]  per Bun namespace (docs/roadmap/bun-compat.md): surface coverage
                                  against target/bun-api/surface.json and Bun's own test files
                                  (fetched by corpus/tools/bun_suite.py) run with `x2 test`, and
                                  the Node tests Bun vendors run with `x2 run`; fails
                                  below 100% coverage or on a failure not in corpus/bun/*.xfail
  capi-test [name ...] [flags]    C API test extensions: x2 vs oracle (--mode=M --gc-stress --gc-verify --driver D --keep-going)
  capi-sync [--check|--record|--force]  rebuild/check capi/include from the oracle + capi/PATCHES, regenerate C API export lists
  fuzz [flags]                    differential random programs; --count N --seed S --level 1-6
  jitfuzz [flags]                 Python and TypeScript miscompile search; --list --family NAME --exhaustive --coverage
  bench [kernel ...] [flags]      check and measure bench/ kernels (instructions by default); appends to bench/history.jsonl
  micro [name|path ...] [flags]   live table of x2 against the oracle on bench/micro/ snippets (or any
                                  programs) by instructions retired (or --metric=cpu|wall); records nothing
  plb [problem[/variant] ...] [flags]  estimated Programming Language Benchmarks standing of x2
                                  against V8 and LuaJIT, from published results; records nothing
  plb-place [problem ...] [flags] x2's rank on each PLB problem page, binary-searched by building and
                                  running the published neighbours on this machine; records nothing
  profile [name|path ...] [flags] samply profile, instruction count, JIT listings and `[jit]` events of
                                  programs chosen as micro chooses them, with a hottest-frames report;
                                  files in target/profile/<time>/
  ops [op ...] [flags]            instructions (or --metric=cpu CPU time) per JavaScript operation in
                                  each x2 tier against bun or node in the matching mode; records nothing
  asm <crate> <symbol-substring> [--target TRIPLE]
                                  release assembly of the matching functions
  dist [--out DIR] [--pgo]        relocatable installation x2-<version>-<os>-<arch>/ and its .tar.gz
                                  (default target/dist; ADR 0176); --pgo ships `cargo x pgo`'s x2
  pgo                             profile-guided optimised x2: instrumented build, training on
                                  corpus/tools/pgo_train.py, merged profile, optimised build in
                                  target/<host>/pgo/x2 (bench/README.md)

`cargo x <command> --help` shows the options of the Python tool behind corpus, t0, bless, lint, status, bench, micro, plb,
plb-place, profile, ops, fuzz, import-probe, cpython-suite and bun-compat.";

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    match dispatch(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(failure) => {
            eprintln!("error: {failure}");
            ExitCode::FAILURE
        }
    }
}

fn dispatch(args: &[String]) -> Result<(), Failure> {
    let Some((command, rest)) = args.split_first() else {
        return Err(Failure::new(USAGE));
    };
    match command.as_str() {
        "gate" => gate::run_command(rest),
        "fuzz" => fuzz::run_command(rest),
        "jitfuzz" => jitfuzz::run_command(rest),
        "corpus" => interpreter_tool("run.py", rest),
        "t0" => interpreter_tool("t0.py", rest),
        "bench" => interpreter_tool("bench.py", rest),
        "micro" => interpreter_tool("micro.py", rest),
        "plb" => interpreter_tool("plb_standing.py", rest),
        "plb-place" => interpreter_tool("plb_place.py", rest),
        "profile" => interpreter_tool("profile.py", rest),
        "ops" => interpreter_tool("ops.py", rest),
        "import-probe" => interpreter_tool("import_probe.py", rest),
        "cpython-suite" => interpreter_tool("cpython_suite.py", rest),
        "bun-compat" => interpreter_tool("bun_compat.py", rest),
        "capi-test" => capi::test_command(rest),
        "capi-sync" => capi::sync_command(rest),
        "bless" => run(&mut tool("bless.py", rest)?),
        "lint" => run(&mut tool("lint.py", rest)?),
        "status" => run(&mut tool("status.py", rest)?),
        "vectors" if rest.is_empty() => vectors::regenerate(),
        "vectors" => Err(Failure::new("usage: cargo x vectors   (no arguments)")),
        "asm" => asm::run_command(rest),
        "dist" => dist::run_command(rest),
        "pgo" => pgo::run_command(rest),
        "help" | "-h" | "--help" => {
            println!("{USAGE}");
            Ok(())
        }
        other => Err(Failure::new(format!(
            "unknown command `{other}`\n\n{USAGE}"
        ))),
    }
}

/// Builds release `x2` unless the run does not use it, then runs the Python tool `script`.
fn interpreter_tool(script: &str, args: &[String]) -> Result<(), Failure> {
    let oracle_only = args
        .iter()
        .any(|arg| arg == "--impl=oracle" || arg == "--impls=oracle")
        || args.windows(2).any(|pair| {
            matches!(
                (pair[0].as_str(), pair[1].as_str()),
                ("--impl" | "--impls", "oracle")
            )
        });
    let explicit = args
        .iter()
        .any(|arg| matches!(arg.as_str(), "--x2" | "-h" | "--help") || arg.starts_with("--x2="));
    if !(oracle_only || explicit) {
        build_x2(Profile::Release, Warnings::Allow)?;
    }
    run(&mut tool(script, args)?)
}
