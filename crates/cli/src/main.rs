//! `x2`: the command-line entry point.
//!
//! - `x2 --dump=tokens|ast|ast-pos|sym|bc|live FILE.py` prints a canonical dump of a file
//!   (front-end dumps match CPython; `bc` prints register bytecode, `live` the bytecode with
//!   its per-instruction live register sets).
//! - `x2 --parse-throughput FILE.py...` times decoding and parsing of the files in-process
//!   and prints one `parse-throughput` line; Gate 1 reads it.
//! - Everything else is a CPython-style command line (`x2 [options] FILE.py|-m MOD|-c CMD|-
//!   [args...]`) parsed by `vm::program::parse_command_line`, which also takes the
//!   interpreter flags (`--driver=match|threaded`, `--gc-stress`, `--gc-verify`, `--gc-stats`,
//!   `--no-quicken`, `--deopt-stress`, `--deopt-seed=N`, `--cache-stats`, `--step-reenter`,
//!   `--hot-loop=N`, `--hot-func=N`, `--no-hot`, `--record[=FILE]`); the exit status is the
//!   program's.

use std::env;
use std::fs;
use std::hint::black_box;
use std::io::{self, Write};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use compiler::{compile, disassemble, dump_live};
use frontend::ast::Mode;
use frontend::dump::{DumpKind, dump};
use frontend::{SyntaxError, lex, parse, symtable};
use vm::{VmThread, program};

const USAGE: &str = "usage: x2 --dump=tokens|ast|ast-pos|sym|bc|live FILE.py\n       x2 --parse-throughput FILE.py...";

/// Timed passes over the file set; the fastest one is reported.
const THROUGHPUT_ROUNDS: usize = 5;

/// Context hooks the C API calls for `PyContext_Enter`/`PyContext_Exit`.
static CAPI_CONTEXT_HOOKS: capi::context::ContextHooks = capi::context::ContextHooks {
    enter: builtins::stdlib::contextvars::capi_context_enter,
    exit: builtins::stdlib::contextvars::capi_context_exit,
};

/// Signal and fork hooks the C API calls for `PyOS_*` and `PySignal_SetWakeupFd`.
static CAPI_OS_HOOKS: capi::pyos::OsHooks = capi::pyos::OsHooks {
    interrupt_occurred: builtins::stdlib::signal::capi_interrupt_occurred,
    set_wakeup_fd: builtins::stdlib::signal::capi_set_wakeup_fd,
    before_fork: builtins::stdlib::posix::capi_before_fork,
    after_fork_parent: builtins::stdlib::posix::capi_after_fork_parent,
    after_fork_child: builtins::stdlib::posix::capi_after_fork_child,
};

fn main() -> ExitCode {
    // Keeps the C API symbols extensions resolve at load time alive through LTO.
    std::hint::black_box(&capi::exports::KEEP);
    let args: Vec<String> = env::args().skip(1).collect();
    if args
        .first()
        .is_some_and(|first| first.starts_with("--dump=") || first == "--parse-throughput")
    {
        return match run(&args) {
            Ok(()) => ExitCode::SUCCESS,
            Err(message) => {
                eprintln!("x2: {message}");
                ExitCode::from(2)
            }
        };
    }
    run_program(&args)
}

/// Clears the OS name Rust's runtime gives the main thread on Apple targets ("main"): CPython's
/// main thread has none (`_thread._get_name()`, faulthandler thread headers).
#[cfg(target_vendor = "apple")]
fn clear_main_thread_name() {
    unsafe extern "C" {
        fn pthread_setname_np(name: *const core::ffi::c_char) -> core::ffi::c_int;
    }
    // SAFETY: names the calling thread with an empty NUL-terminated string.
    unsafe { pthread_setname_np(c"".as_ptr()) };
}

/// The run mode: parses the command line, starts an interpreter and runs the target.
fn run_program(args: &[String]) -> ExitCode {
    #[cfg(target_vendor = "apple")]
    clear_main_thread_name();
    let program_name = env::args().next().unwrap_or_else(|| "x2".to_owned());
    let invocation = match program::parse_command_line(args, &|name| env::var(name).ok()) {
        Ok(program::Command::Run(invocation)) => invocation,
        Ok(program::Command::Version(level)) => {
            print!("{}", program::version_text(level));
            return ExitCode::SUCCESS;
        }
        Ok(program::Command::Help) => {
            print!("{}", program::help_text(&program_name));
            return ExitCode::SUCCESS;
        }
        Ok(program::Command::Print(text)) => {
            print!("{text}");
            return ExitCode::SUCCESS;
        }
        Err(program::CliError::Usage(message)) => {
            eprint!("{message}\n{}", program::usage_text(&program_name));
            return ExitCode::from(2);
        }
        Err(program::CliError::Fatal(message)) => {
            eprint!("{message}");
            return ExitCode::FAILURE;
        }
    };
    let mut vm = match VmThread::new(invocation.config) {
        Ok(vm) => vm,
        Err(error) => {
            eprintln!("x2: {error}");
            return ExitCode::FAILURE;
        }
    };
    let options = builtins::InstallOptions {
        argv: invocation.argv.clone(),
        path: Some(invocation.path.clone()),
        bytes_warning: invocation.bytes_warning,
        warnoptions: invocation.warnoptions.clone(),
    };
    if program::configure(&mut vm, &invocation).is_err()
        || builtins::install_with_options(&mut vm, &options).is_err()
    {
        let exception = vm.rt.take_exception();
        eprint!("{}", vm::traceback::format_exception(&mut vm, exception));
        return ExitCode::FAILURE;
    }
    capi::context::set_context_hooks(&CAPI_CONTEXT_HOOKS);
    capi::pyos::set_os_hooks(&CAPI_OS_HOOKS);
    jit::install(&mut vm);
    vm::interpreters::set_new_interpreter_hook(|vm| {
        jit::install(vm);
    });
    let status = program::run(&mut vm, &invocation.target);
    drop(vm);
    if program::unhandled_keyboard_interrupt() {
        return ExitCode::from(program::exit_via_sigint());
    }
    ExitCode::from(status)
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
            let kind = if name == "bc" || name == "live" {
                None
            } else {
                Some(DumpKind::from_name(name).ok_or_else(|| USAGE.to_owned())?)
            };
            let raw = read(path)?;
            let output = kind.map_or_else(
                || {
                    dump_bytecode(&raw, path, name == "live")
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

/// The register bytecode of a file (`--dump=bc`), or with `live` its live register sets
/// (`--dump=live`).
fn dump_bytecode(raw: &[u8], filename: &str, live: bool) -> Result<String, SyntaxError> {
    let source = lex::decode(raw)?;
    let mut ast = parse::parse(&source, Mode::Module)?;
    let symbols = symtable::build(&mut ast)?;
    compile(&ast, &symbols, filename).map(|code| {
        if live {
            dump_live(&code)
        } else {
            disassemble(&code)
        }
    })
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
    use super::dump_bytecode;

    #[test]
    fn bytecode_dump_runs_the_complete_frontend_and_compiler_pipeline() {
        let output = dump_bytecode(b"x = 1\n", "example.py", false).expect("valid source");
        assert!(output.contains("file=example.py"));
        assert!(output.contains("LOAD_SMALLINT"));
        assert!(output.contains("STORE_NAME"));
    }

    #[test]
    fn live_dump_compiles_the_file_too() {
        let source =
            b"def f(n):\n    s = 0\n    while n:\n        s += n\n        n -= 1\n    return s\n";
        let live = dump_bytecode(source, "loop.py", true).expect("valid source");
        let plain = dump_bytecode(source, "loop.py", false).expect("valid source");
        assert!(!live.is_empty());
        assert_ne!(live, plain, "the live dump adds the register sets");
    }

    #[test]
    fn bytecode_dump_preserves_syntax_error_lines_from_every_stage() {
        for (raw, line) in [
            (b"\0".as_slice(), 0),
            (b"def f(:\n", 1),
            (b"nonlocal x\n", 1),
            (b"\nreturn 1\n", 2),
        ] {
            let error = dump_bytecode(raw, "error.py", false).expect_err("invalid source");
            assert_eq!(error.line, line);
        }
    }
}
