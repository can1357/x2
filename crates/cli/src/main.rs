//! `x2`: the command-line entry point.
//!
//! - `x2 --dump=tokens|ast|ast-pos|sym|bc FILE.py` prints a canonical dump of a
//!   file (front-end dumps match CPython; `bc` prints register bytecode).
//! - `x2 --parse-throughput FILE.py...` times decoding and parsing of the files in-process
//!   and prints one `parse-throughput` line; Gate 1 reads it.
//! - `x2 [--driver=match|threaded] [--gc-stress] [--gc-verify] [--gc-stats] [--no-quicken]
//!   [--deopt-stress] [--deopt-seed=N] [--cache-stats] [--step-reenter] [-b|-bb] [-W FILTER]
//!   FILE.py` runs a program; the exit status is the program's.

use std::env;
use std::fs;
use std::hint::black_box;
use std::io::{self, Write};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use compiler::{compile, disassemble};
use frontend::ast::Mode;
use frontend::dump::{DumpKind, dump};
use frontend::{SyntaxError, lex, parse, symtable};
use vm::{Driver, Quicken, VmConfig, VmThread, program};

const USAGE: &str = "usage: x2 [interpreter flags] [-b|-bb] [-W FILTER] FILE.py [args...]\n       x2 --dump=tokens|ast|ast-pos|sym|bc FILE.py\n       x2 --parse-throughput FILE.py...";

/// Timed passes over the file set; the fastest one is reported.
const THROUGHPUT_ROUNDS: usize = 5;

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    if let Some(status) = run_program(&args) {
        return status;
    }
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("x2: {message}");
            ExitCode::from(2)
        }
    }
}

/// `--deopt-seed=N`: decimal, or hexadecimal after `0x`, up to 64 bits.
fn parse_seed(text: &str) -> Option<u64> {
    match text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        Some(hex) => u64::from_str_radix(hex, 16).ok(),
        None => text.parse().ok(),
    }
}

/// The run mode: interpreter flags, a script, then its arguments. `None` for dump
/// and throughput modes or unknown interpreter flags.
fn run_program(args: &[String]) -> Option<ExitCode> {
    let (path, config, options) = program_options(args)?;
    let mut vm = match VmThread::new(config) {
        Ok(vm) => vm,
        Err(error) => {
            eprintln!("x2: {error}");
            return Some(ExitCode::FAILURE);
        }
    };
    if builtins::install_with_options(&mut vm, &options).is_err() {
        let exception = vm.rt.take_exception();
        eprint!("{}", vm::traceback::format_exception(&mut vm, exception));
        return Some(ExitCode::FAILURE);
    }
    Some(ExitCode::from(program::run_file(&mut vm, path)))
}

/// Parses interpreter options without starting a VM or opening the script.
fn program_options(args: &[String]) -> Option<(&str, VmConfig, builtins::InstallOptions)> {
    let mut config = VmConfig {
        hash_seed: env::var("PYTHONHASHSEED")
            .ok()
            .and_then(|seed| seed.parse().ok()),
        ..VmConfig::default()
    };
    let mut bytes_warning = 0_u8;
    let mut warnoptions = Vec::new();
    if let Ok(environment) = env::var("PYTHONWARNINGS") {
        for option in environment.split(',').filter(|option| !option.is_empty()) {
            push_warning_option(&mut warnoptions, option);
        }
    }
    let mut script_index = 0;
    while let Some(flag) = args.get(script_index) {
        match flag.as_str() {
            "--driver=match" => config.driver = Driver::Match,
            "--driver=threaded" => config.driver = Driver::Threaded,
            "--gc-stress" => config.gc_stress = true,
            "--gc-verify" => config.gc_verify = true,
            "--gc-stats" => config.gc_stats = true,
            "--no-quicken" => config.quicken = Quicken::Off,
            "--deopt-stress" => config.quicken = Quicken::DeoptStress,
            "--cache-stats" => config.cache_stats = true,
            seed if seed.starts_with("--deopt-seed=") => {
                config.deopt_seed = parse_seed(&seed["--deopt-seed=".len()..])?;
            }
            "--step-reenter" => config.step_reenter = true,
            "-b" => bytes_warning = bytes_warning.saturating_add(1),
            "-bb" => bytes_warning = bytes_warning.saturating_add(2),
            "-W" => {
                script_index += 1;
                push_warning_option(&mut warnoptions, args.get(script_index)?);
            }
            "--" => {
                script_index += 1;
                break;
            }
            value if value.starts_with("-W") => {
                push_warning_option(&mut warnoptions, &value[2..]);
            }
            value if value.starts_with('-') => return None,
            _ => break,
        }
        script_index += 1;
    }
    let script_args = args.get(script_index..)?;
    let path = script_args.first()?;
    let options = builtins::InstallOptions {
        argv: script_args.to_vec(),
        path: None,
        bytes_warning,
        warnoptions,
    };
    Some((path, config, options))
}

fn push_warning_option(options: &mut Vec<String>, option: &str) {
    options.retain(|previous| previous != option);
    options.push(option.to_owned());
}

fn run(args: &[String]) -> Result<(), String> {
    match args {
        [option, paths @ ..] if option == "--parse-throughput" && !paths.is_empty() => {
            parse_throughput(paths)
        }
        [option, path] => {
            let name = option
                .strip_prefix("--dump=")
                .ok_or_else(|| USAGE.to_owned())?;
            let kind = if name == "bc" {
                None
            } else {
                Some(DumpKind::from_name(name).ok_or_else(|| USAGE.to_owned())?)
            };
            let raw = read(path)?;
            let output = kind.map_or_else(
                || {
                    dump_bytecode(&raw, path)
                        .unwrap_or_else(|error| format!("SyntaxError line={}\n", error.line))
                },
                |kind| dump(kind, &raw),
            );
            io::stdout()
                .write_all(output.as_bytes())
                .map_err(|err| format!("cannot write to stdout: {err}"))
        }
        _ => Err(USAGE.to_owned()),
    }
}

fn dump_bytecode(raw: &[u8], filename: &str) -> Result<String, SyntaxError> {
    let source = lex::decode(raw)?;
    let mut ast = parse::parse(&source, Mode::Module)?;
    let symbols = symtable::build(&mut ast)?;
    compile(&ast, &symbols, filename).map(|code| disassemble(&code))
}

fn read(path: &str) -> Result<Vec<u8>, String> {
    fs::read(path).map_err(|err| format!("cannot read {path}: {err}"))
}

/// Decodes and parses every file `THROUGHPUT_ROUNDS` times and reports the fastest pass.
/// Files that fail to decode or parse still count: rejecting them is front-end work too.
fn parse_throughput(paths: &[String]) -> Result<(), String> {
    let sources: Vec<Vec<u8>> = paths
        .iter()
        .map(|path| read(path))
        .collect::<Result<_, _>>()?;
    let bytes: usize = sources.iter().map(Vec::len).sum();
    let mut best = Duration::MAX;
    for _ in 0..THROUGHPUT_ROUNDS {
        let start = Instant::now();
        for raw in &sources {
            if let Ok(src) = lex::decode(raw) {
                black_box(parse::parse(&src, Mode::Module).is_ok());
            }
        }
        best = best.min(start.elapsed());
    }
    let seconds = best.as_secs_f64();
    let mib_per_s = bytes as f64 / (1024.0 * 1024.0) / seconds;
    println!(
        "parse-throughput mib_per_s={mib_per_s:.2} bytes={bytes} files={} seconds={seconds:.6}",
        sources.len()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{dump_bytecode, program_options};

    #[test]
    fn runtime_warning_options_preserve_script_arguments_and_filter_order() {
        let args: Vec<String> = [
            "-b",
            "-b",
            "-Wignore",
            "-W",
            "error",
            "-Wignore",
            "script.py",
            "-bb",
            "-Werror",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let (path, _, options) = program_options(&args).expect("runtime options");
        assert_eq!(path, "script.py");
        assert_eq!(options.bytes_warning, 2);
        assert_eq!(options.argv, ["script.py", "-bb", "-Werror"]);
        assert!(
            options
                .warnoptions
                .ends_with(&["error".into(), "ignore".into()])
        );
    }

    #[test]
    fn runtime_double_bytes_flag_and_option_terminator_are_parsed() {
        let args = ["-bb", "--", "-script.py"].map(str::to_owned);
        let (path, _, options) = program_options(&args).expect("option terminator");
        assert_eq!(path, "-script.py");
        assert_eq!(options.bytes_warning, 2);
        assert_eq!(options.argv, ["-script.py"]);
        assert!(program_options(&["-W".to_owned()]).is_none());
    }

    #[test]
    fn bytecode_dump_runs_the_complete_frontend_and_compiler_pipeline() {
        let output = dump_bytecode(b"x = 1\n", "example.py").expect("valid source");
        assert!(output.contains("file=example.py"));
        assert!(output.contains("LOAD_SMALLINT"));
        assert!(output.contains("STORE_NAME"));
    }

    #[test]
    fn bytecode_dump_preserves_syntax_error_lines_from_every_stage() {
        for (raw, line) in [
            (b"\0".as_slice(), 0),
            (b"def f(:\n", 1),
            (b"nonlocal x\n", 1),
            (b"\nreturn 1\n", 2),
        ] {
            let error = dump_bytecode(raw, "error.py").expect_err("invalid source");
            assert_eq!(error.line, line);
        }
    }
}
