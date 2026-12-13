//! `x2`: the command-line entry point.
//!
//! - `x2 --dump=tokens|ast|ast-pos|sym|bc|live FILE.py` prints a canonical dump of a file
//!   (front-end dumps match CPython; `bc` prints register bytecode, `live` the bytecode with
//!   its per-instruction live register sets).
//!   `bc` and `live` also take `TypeScript`/`JavaScript` files (`.ts`, `.mts`, `.cts`, `.js`,
//!   `.mjs`, `.cjs`), compiled by the `ts` crate.
//! - `x2 --wasm-dump=asm FILE.wasm` prints the machine code a WebAssembly module compiles to.
//! - `x2 FILE.wasm [args...]` runs a WebAssembly module with WASI preview1: its `_start`
//!   (else `main`) export runs with the arguments from `FILE.wasm` on and the process
//!   environment; `proc_exit(n)` ends `x2` with status `n`.
//! - `x2 --parse-throughput FILE.py...` times decoding and parsing of the files in-process
//!   and prints one `parse-throughput` line; Gate 1 reads it.
//! - Bun's commands (`vm::program::parse_command_line`), when the first argument is one of
//!   them: `x2 run FILE [args...]` runs `FILE` as `x2 FILE` does; `x2 -e CODE [args...]`
//!   (`--eval`) runs `CODE` as a JavaScript module named `[eval]` in the current directory;
//!   `x2 -p CODE` (`--print`) prints the value of the script `CODE`; `x2 test [flags]
//!   [filters|paths]` is `bun test` (the bundled runner `internal:bun/test/cli`: bunfig.toml
//!   `[test]`, `-t`, `--timeout`, `--bail`, preloads, Bun's report and exit status). With `-e`,
//!   `-p` and `test`, `process.argv` is `[execPath, ...args]` as in Bun. A JavaScript file
//!   runs with `x2 FILE.js`, as `bun FILE.js` does, so `process.execPath` is a Bun-compatible
//!   front end for Bun's own tests (`bunExe()`).
//! - Everything else is a CPython-style command line (`x2 [options] FILE.py|-m MOD|-c CMD|-
//!   [args...]`) parsed by `vm::program::parse_command_line`, which also takes the
//!   interpreter flags (`--driver=match|threaded`, `--gc-stress`, `--gc-at=N`, `--gc-verify`,
//!   `--gc-stats`, `--no-quicken`, `--deopt-stress`, `--deopt-seed=N`, `--cache-stats`,
//!   `--step-reenter`, `--hot-loop=N`, `--hot-func=N`, `--no-hot`, `--record[=FILE]`);
//!   the exit status is the program's.

#[cfg(all(
    any(target_os = "macos", target_os = "linux"),
    any(target_arch = "aarch64", target_arch = "x86_64"),
))]
mod crash;
mod profile;
#[cfg(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "linux", target_arch = "x86_64", target_env = "gnu", target_pointer_width = "64"),
))]
mod steps;

use std::env;
use std::ffi::OsString;
use std::fs;
use std::hint::black_box;
use std::io::{self, Write};
use std::path::Path;
use std::process::ExitCode;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};

use compiler::{compile, disassemble, dump_live};
use frontend::ast::Mode;
use frontend::dump::{DumpKind, dump};
use frontend::token::Span;
use frontend::{SyntaxError, SyntaxErrorKind, lex, parse, symtable};
use vm::image::file as image;
use vm::{Interpreter, program};

const USAGE: &str = "usage: x2 --dump=tokens|ast|ast-pos|sym|bc|live FILE.py\n       x2 --parse-throughput FILE.py...";

const WASM_USAGE: &str = "usage: x2 --wasm-dump=asm FILE.wasm";

/// The extensions of the files `--dump=bc|live` compiles as `TypeScript`/`JavaScript`.
const TS_EXTENSIONS: [&str; 8] = ["ts", "mts", "cts", "tsx", "js", "mjs", "cjs", "jsx"];

/// Timed passes over the file set; the fastest one is reported.
const THROUGHPUT_ROUNDS: usize = 5;

/// Context hooks the C API calls for `PyContext_Enter`/`PyContext_Exit`.
static CAPI_CONTEXT_HOOKS: capi::context::ContextHooks = capi::context::ContextHooks {
    enter: builtins::stdlib::contextvars::capi_context_enter,
    exit: builtins::stdlib::contextvars::capi_context_exit,
    get: builtins::stdlib::contextvars::capi_var_get,
};

/// Signal and fork hooks the C API calls for `PyOS_*` and `PySignal_SetWakeupFd`.
static CAPI_OS_HOOKS: capi::pyos::OsHooks = capi::pyos::OsHooks {
    interrupt_occurred: builtins::stdlib::signal::capi_interrupt_occurred,
    set_wakeup_fd: builtins::stdlib::signal::capi_set_wakeup_fd,
    before_fork: builtins::stdlib::posix::capi_before_fork,
    after_fork_parent: builtins::stdlib::posix::capi_after_fork_parent,
    after_fork_child: builtins::stdlib::posix::capi_after_fork_child,
};

unsafe extern "C" {
    fn fcntl(fd: core::ffi::c_int, command: core::ffi::c_int, ...) -> core::ffi::c_int;
    fn close(fd: core::ffi::c_int) -> core::ffi::c_int;
}

/// `F_GETFD` (1 on macOS and Linux).
const F_GETFD: core::ffi::c_int = 1;

/// Bit `fd` is set when the standard descriptor `fd` (0–2) was closed when the process started.
static CLOSED_AT_START: AtomicU8 = AtomicU8::new(0);

/// Records which standard descriptors are closed at start-up. Rust's runtime reopens closed
/// ones on `/dev/null` before `main` (`std`'s `sanitize_standard_fds`, run by `lang_start`),
/// after which a closed descriptor and a `/dev/null` redirection look alike; a static
/// initializer runs before that.
extern "C" fn probe_standard_fds() {
    let mut closed = 0;
    for fd in 0..3 {
        // SAFETY: `F_GETFD` only queries the descriptor table; it fails only for a descriptor
        // that is not open.
        if unsafe { fcntl(fd, F_GETFD) } == -1 {
            closed |= 1 << fd;
        }
    }
    CLOSED_AT_START.store(closed, Ordering::Relaxed);
}

/// Runs [`probe_standard_fds`] as a static initializer, before Rust's runtime start-up.
#[used]
#[cfg_attr(
    target_vendor = "apple",
    unsafe(link_section = "__DATA,__mod_init_func")
)]
#[cfg_attr(target_os = "linux", unsafe(link_section = ".init_array"))]
static PROBE_STANDARD_FDS: extern "C" fn() = probe_standard_fds;

/// Closes again the standard descriptors that were closed when the process started (Rust's
/// runtime opened `/dev/null` on them): CPython leaves them closed, so `sys.stdin`,
/// `sys.stdout` and `sys.stderr` are `None` for them.
fn reclose_standard_fds() {
    let closed = CLOSED_AT_START.load(Ordering::Relaxed);
    for fd in 0..3 {
        if closed & (1 << fd) != 0 {
            // SAFETY: closes the `/dev/null` descriptor Rust's runtime opened; nothing holds it.
            unsafe { close(fd) };
        }
    }
}

/// Records where this binary's build keeps the checkout and the C modules
/// (`vm::program::BuildTree`, which says why only this crate compiles them in).
fn record_build_tree() {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let checkout = manifest
        .parent()
        .and_then(Path::parent)
        .unwrap_or(manifest)
        .to_path_buf();
    // `OUT_DIR` is `<profile>/build/cli-<hash>/out`, or `<profile>/build/cli/<hash>/out` in
    // Cargo's newer layout.
    let out = Path::new(env!("OUT_DIR"));
    let profile = out
        .ancestors()
        .skip(2)
        .take(2)
        .find(|directory| directory.file_name() == Some("build".as_ref()))
        .and_then(Path::parent)
        .unwrap_or(out);
    program::set_build_tree(program::BuildTree {
        checkout,
        profile: profile.to_path_buf(),
    });
}

fn main() -> ExitCode {
    #[cfg(all(
        any(target_os = "macos", target_os = "linux"),
        any(target_arch = "aarch64", target_arch = "x86_64"),
    ))]
    crash::install();
    // Keeps the C API symbols extensions resolve at load time alive through LTO.
    std::hint::black_box(&capi::exports::KEEP);
    // Likewise the Node-API and libuv symbols addons resolve (`napi/exports.*`).
    std::hint::black_box(&napi::exports::KEEP);
    reclose_standard_fds();
    record_build_tree();
    let raw: Vec<OsString> = env::args_os().skip(1).collect();
    // Options and targets are parsed from the text; arguments that are not UTF-8 reach
    // `sys.argv` surrogate-escaped from `raw` ([`run_program`]).
    let args: Vec<String> = raw
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    match vm::standalone::load() {
        Ok(Some((name, source))) => return run_program(program::standalone_command(name, source, &args), &raw),
        Ok(None) => (),
        Err(error) => {
            eprintln!("x2: cannot open executable image: {error}");
            return ExitCode::FAILURE;
        }
    }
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
    if args
        .first()
        .is_some_and(|first| first.starts_with("--wasm-dump="))
    {
        return match wasm_dump(&args) {
            Ok(()) => ExitCode::SUCCESS,
            Err(message) => {
                eprintln!("x2: {message}");
                ExitCode::from(2)
            }
        };
    }
    if args.first().is_some_and(|first| is_wasm_file(first)) {
        return run_wasm(&args);
    }
    if let Some(ui_path) = detect_ui_ssr_target(&args) {
        return run_ui_ssr(&ui_path);
    }
    run_program(program::parse_command_line(&args, &|name| env::var(name).ok()), &raw)
}

/// Detects `x2 FILE.sui [--ssr]`, `x2 --ssr FILE.sui`, `x2 FILE.tsx --ssr`, or `x2 --ssr FILE.tsx`.
fn detect_ui_ssr_target(args: &[String]) -> Option<String> {
    let has_ssr = args.iter().any(|a| a == "--ssr");
    let file = args.iter().find(|a| !a.starts_with('-'))?;
    let ext = Path::new(file)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)?;
    if ext == "sui" || (has_ssr && matches!(ext.as_str(), "tsx" | "jsx")) {
        Some(file.clone())
    } else {
        None
    }
}

/// Renders a `.sui`, `.tsx`, or `.jsx` component to HTML via `HtmlHost` (`--ssr`).
fn run_ui_ssr(path: &str) -> ExitCode {
    let mut interp = match Interpreter::new(vm::VmConfig::default()) {
        Ok(interp) => interp,
        Err(error) => {
            eprintln!("x2: {error}");
            return ExitCode::FAILURE;
        }
    };
    let vm = interp.main_context_mut();
    let options = builtins::InstallOptions::default();
    if builtins::install_with_options(vm, &options).is_err() || sui::install(vm).is_err() {
        let exc = vm.rt.take_exception();
        eprint!("{}", vm::traceback::format_exception(vm, exc));
        return ExitCode::FAILURE;
    }
    match sui::render_file_ssr(vm, Path::new(path)) {
        Ok(html) => {
            println!("{html}");
            ExitCode::SUCCESS
        }
        Err(message) => {
            eprintln!("x2: {message}");
            ExitCode::FAILURE
        }
    }
}

/// Whether the command-line argument `arg` names a WebAssembly module (`FILE.wasm`).
fn is_wasm_file(arg: &str) -> bool {
    !arg.starts_with('-')
        && Path::new(arg)
            .extension()
            .is_some_and(|extension| extension == "wasm")
}

/// `x2 --wasm-dump=asm FILE.wasm`: prints the module's assembly listing.
fn wasm_dump(args: &[String]) -> Result<(), String> {
    let [option, path] = args else {
        return Err(WASM_USAGE.to_owned());
    };
    if option != "--wasm-dump=asm" {
        return Err(WASM_USAGE.to_owned());
    }
    let raw = read(path)?;
    let module = wasm::Engine::new()
        .compile(&raw)
        .map_err(|err| format!("wasm error: {err}"))?;
    io::stdout()
        .write_all(module.dump_asm().as_bytes())
        .map_err(|err| format!("cannot write to stdout: {err}"))
}

/// `x2 FILE.wasm [args...]`: runs the module with WASI preview1 and returns its exit status.
fn run_wasm(args: &[String]) -> ExitCode {
    match execute_wasm(args) {
        Ok(status) => ExitCode::from(status),
        Err(wasm::WasmError::Trap(trap)) if trap.code == wasm::TrapCode::ProcExit => {
            let _ = io::stdout().flush();
            // A process exit status is its low eight bits.
            ExitCode::from(trap.detail.to_le_bytes()[0])
        }
        Err(err) => {
            let _ = io::stdout().flush();
            eprintln!("x2: wasm error: {err}");
            ExitCode::FAILURE
        }
    }
}

/// Compiles and instantiates `args[0]` with WASI arguments `args` and the inherited
/// environment, then calls its `_start` export, or else `main`. The status is 0, or the low
/// eight bits of `main`'s first `i32` result.
fn execute_wasm(args: &[String]) -> Result<u8, wasm::WasmError> {
    let raw = fs::read(&args[0]).map_err(wasm::WasmError::Io)?;
    let module = wasm::Engine::new().compile(&raw)?;
    let wasi = wasm::WasiCtx::inherit().with_args(args.to_vec());
    let mut imports = wasm::Imports::new();
    imports.define_wasi(&wasi);
    let instance = wasm::Instance::new(&module, &imports)?;
    let entry = ["_start", "main"]
        .into_iter()
        .find(|name| instance.exported_func(name).is_some())
        .ok_or_else(|| {
            wasm::WasmError::Io(io::Error::new(
                io::ErrorKind::NotFound,
                "the module exports no `_start` or `main` function",
            ))
        })?;
    let results = instance.call(entry, &[])?;
    let _ = io::stdout().flush();
    Ok(match results.first() {
        Some(wasm::WasmVal::I32(status)) if entry == "main" => status.to_le_bytes()[0],
        _ => 0,
    })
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

/// The heap image writer (`X2_HEAP_IMAGE=write`, ADR 0213): builds the start-up of
/// `invocation`'s profile as for a capture, writes the image (or records why it cannot) and
/// returns. Its only caller returns this status before looking at the target, so the writer
/// never runs the program, whatever its target is.
fn write_image(invocation: &program::Invocation) -> ExitCode {
    let Some(mut plan) = image::Plan::of(invocation) else {
        return ExitCode::SUCCESS;
    };
    vm::js_runtime::event_loop::set_program_thread();
    let Ok(mut interp) = Interpreter::new(invocation.config) else {
        return ExitCode::FAILURE;
    };
    let vm = interp.main_context_mut();
    let options = install_options(invocation);
    let captured = build_for_capture(vm, invocation, &options, plan.profile).and_then(|probes| {
        plan.add_probes(&probes);
        vm::image::capture(vm, &plan.key, &probes).map_err(|refusal| refusal.to_string())
    });
    // The detached writer's standard error is null; run by hand, it says why it wrote nothing.
    if let Err(reason) = plan.store(captured) {
        eprintln!("x2: heap image {}: not written ({reason})", plan.profile.name());
    }
    ExitCode::SUCCESS
}

/// Builds `invocation`'s start-up up to `profile`'s capture point as for a heap image
/// (ADR 0213): `program::configure` and `builtins::install_with_options` while
/// `vm::image::capturing`, then for the `Site` profile `program::startup_through_site`;
/// then takes the process's environment out (`builtins::detach_process_state`). Returns the
/// files the capture records beyond the key's.
///
/// # Errors
/// Why the start-up cannot be captured.
fn build_for_capture(
    vm: &mut vm::VmThread,
    invocation: &program::Invocation,
    options: &builtins::InstallOptions,
    profile: vm::image::Profile,
) -> Result<Vec<std::path::PathBuf>, String> {
    vm::image::set_capturing(true);
    let installed =
        program::configure(vm, invocation).is_ok() && builtins::install_with_options(vm, options).is_ok();
    vm::image::set_capturing(false);
    if !installed {
        vm.rt.clear_exception();
        return Err("the start-up failed".to_owned());
    }
    let probes = match profile {
        vm::image::Profile::Base => Vec::new(),
        vm::image::Profile::Site => {
            program::startup_through_site(vm).map_err(|_| "importing site failed".to_owned())?;
            image::site_probes(vm)?
        }
    };
    if builtins::detach_process_state(vm).is_err() {
        vm.rt.clear_exception();
        return Err("the environment cannot be detached".to_owned());
    }
    Ok(probes)
}

/// The options `builtins::install_with_options` gets for `invocation`.
fn install_options(invocation: &program::Invocation) -> builtins::InstallOptions {
    builtins::InstallOptions {
        argv: invocation.argv.clone(),
        path: Some(invocation.path.clone()),
        bytes_warning: invocation.bytes_warning,
        warnoptions: invocation.warnoptions.clone(),
        leaves_off: invocation.leaves_off,
    }
}

/// The interpreter restored from `plan`'s heap image (ADR 0213), or `None`: no image yet
/// (the writer is started), a stale image (removed, and the writer started), the writer
/// refused, or the restore failed (the image is removed and the failure recorded, so the
/// writer is not started again until the key changes).
/// `X2_HEAP_IMAGE=info` says which on standard error.
fn restore_image(plan: &image::Plan, mode: image::Mode, config: vm::VmConfig) -> Option<Box<Interpreter>> {
    let (restored, outcome) = match plan.read() {
        Some(bytes) => match vm::image::restore(config, &bytes, &plan.key) {
            Ok(interp) => (Some(interp), "hit".to_owned()),
            Err(vm::StartError::ImageStale(reason)) => {
                plan.discard();
                plan.spawn_writer();
                (None, format!("stale ({reason})"))
            }
            Err(error) => {
                plan.discard();
                plan.refuse(&format!("restoring failed: {error}"));
                (None, format!("failed ({error})"))
            }
        },
        None => match plan.refusal() {
            Some(reason) => (None, format!("refused ({reason})")),
            None => {
                plan.spawn_writer();
                (None, "miss".to_owned())
            }
        },
    };
    if mode == image::Mode::Info {
        eprintln!("x2: heap image {}: {outcome}", plan.profile.name());
    }
    restored
}

/// The run mode: parses the command line (`args`, the text of the OS arguments `raw`),
/// starts an interpreter and runs the target.
fn run_program(command: Result<program::Command, program::CliError>, raw: &[OsString]) -> ExitCode {
    #[cfg(target_vendor = "apple")]
    clear_main_thread_name();
    let program_name = env::args_os().next().map_or_else(
        || "x2".to_owned(),
        |name| name.to_string_lossy().into_owned(),
    );
    let invocation = match command {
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
    // The heap image writer (ADR 0213) builds the start-up, writes the image and exits here,
    // before anything looks at the target: it never runs the program.
    let mode = image::Mode::from_env();
    if mode == image::Mode::Write {
        return write_image(&invocation);
    }
    let trailing = program::trailing_argv(&invocation);
    let os_tail = &raw[raw.len() - trailing..];
    // A script path that is not UTF-8: the file is opened, and `__file__` made, from its bytes.
    if let program::Target::Script(_) = &invocation.target
        && let Some(script) = os_tail.first()
        && script.to_str().is_none()
    {
        program::set_script_os_path(script.clone());
    }
    if let program::Target::Command(code) = &invocation.target
        && let Some(arg) = raw
            .len()
            .checked_sub(trailing + 1)
            .and_then(|at| raw.get(at))
        && arg.to_str().is_none()
    {
        // The argument is the command, or an ASCII option cluster ending in `c` before it.
        let prefix = arg.to_string_lossy().len() - code.len();
        if let Some(message) = program::undecodable_command(&arg.as_encoded_bytes()[prefix..]) {
            eprint!("{message}");
            return ExitCode::FAILURE;
        }
    }
    // The thread that runs the program owns libuv's default loop (ADR 0202): its JS host does
    // all I/O there, and an addon's `uv_default_loop()` is that loop, as in Node. The loop is
    // made when the host first needs one.
    vm::js_runtime::event_loop::set_program_thread();
    // Heap images (ADR 0213): the start-up's state restored from an image when one is valid;
    // a cold start-up otherwise, which starts the writer of the image it lacked.
    let plan = match mode {
        image::Mode::Off | image::Mode::Roundtrip => None,
        _ => image::Plan::of(&invocation),
    };
    let restored = plan
        .as_ref()
        .filter(|_| mode.restores())
        .and_then(|plan| restore_image(plan, mode, invocation.config));
    let from_image = restored.is_some();
    let mut interp = match restored {
        Some(interp) => interp,
        None => match Interpreter::new(invocation.config) {
            Ok(interp) => interp,
            Err(error) => {
                eprintln!("x2: {error}");
                return ExitCode::FAILURE;
            }
        },
    };
    let vm = interp.main_context_mut();
    capi::pyos::publish_hash_secret(&vm.rt);
    let options = install_options(&invocation);
    let profile = plan.as_ref().map_or_else(
        || if invocation.flags.no_site { vm::image::Profile::Base } else { vm::image::Profile::Site },
        |plan| plan.profile,
    );
    let installed = if from_image {
        program::configure_process(vm, &invocation).is_ok()
            && builtins::install_process_state(vm, &options, profile).is_ok()
    } else if mode == image::Mode::Roundtrip || (mode == image::Mode::Verify && plan.is_some()) {
        // `roundtrip` and `verify` build the start-up as for a capture, compare a restored
        // copy with it (a difference exits with status 70), install its process-bound part
        // and run the program on it.
        let compared = build_for_capture(vm, &invocation, &options, profile).and_then(|_| match &plan {
            Some(plan) if mode == image::Mode::Verify => match plan.read() {
                Some(bytes) => vm::image::verify(vm, bytes.to_vec(), &plan.key)
                    .map(|paired| eprintln!("x2: heap image {} verified: {paired} objects", profile.name())),
                None => {
                    eprintln!("x2: heap image {}: none to verify", profile.name());
                    Ok(())
                }
            },
            _ => vm::image::roundtrip(vm).map(drop),
        });
        if let Err(difference) = compared {
            eprintln!("x2: heap image: {difference}");
            return ExitCode::from(70);
        }
        program::configure_process(vm, &invocation).is_ok()
            && builtins::install_process_state(vm, &options, profile).is_ok()
    } else {
        program::configure(vm, &invocation).is_ok() && builtins::install_with_options(vm, &options).is_ok()
    };
    if !installed
        || (os_tail.iter().any(|arg| arg.to_str().is_none())
            && program::decode_os_argv(vm, os_tail).is_err())
    {
        let exception = vm.rt.take_exception();
        eprint!("{}", vm::traceback::format_exception(vm, exception));
        return ExitCode::FAILURE;
    }
    capi::context::set_context_hooks(&CAPI_CONTEXT_HOOKS);
    capi::pyos::set_os_hooks(&CAPI_OS_HOOKS);
    napi::install();
    jit::install(vm);
    if sui::install(vm).is_err() {
        let exception = vm.rt.take_exception();
        eprint!("{}", vm::traceback::format_exception(vm, exception));
        return ExitCode::FAILURE;
    }
    if builtins::sys::refresh_builtin_module_names(vm).is_err() {
        let exception = vm.rt.take_exception();
        eprint!("{}", vm::traceback::format_exception(vm, exception));
        return ExitCode::FAILURE;
    }
    vm::interpreters::set_new_interpreter_hook(|vm| {
        jit::install(vm);
        let _ = sui::install(vm);
    });
    // The remote-debugging channel (ADR 0122): `sys.remote_exec` and `_remote_debugging`.
    builtins::stdlib::remote_debugging::start_listener(vm);
    if invocation.profiles.steps > 0 {
        if invocation.profiles.writes_files() {
            eprintln!("x2: --steps ends execution before exit profiles can be written; run it separately");
            return ExitCode::FAILURE;
        }
        cfg_select! {
            any(
                all(target_os = "macos", target_arch = "aarch64"),
                all(target_os = "linux", target_arch = "x86_64", target_env = "gnu", target_pointer_width = "64"),
            ) => {
                if let Err(error) = steps::start(invocation.profiles.steps, invocation.profiles.steps_after) {
                    eprintln!("x2: cannot start --steps: {error}");
                    return ExitCode::FAILURE;
                }
            }
            _ => {
                eprintln!("x2: --steps requires arm64 macOS or x86-64 Linux (glibc)");
                return ExitCode::FAILURE;
            }
        }
    } else {
        profile::start(vm, invocation.profiles);
    }
    #[cfg(all(
        any(target_os = "macos", target_os = "linux"),
        any(target_arch = "aarch64", target_arch = "x86_64"),
    ))]
    crash::attach(vm);
    let (status, js_main) = program::run_cli(vm, &invocation.target);
    builtins::stdlib::remote_debugging::stop_listener();
    if js_main {
        let status = if program::unhandled_keyboard_interrupt() {
            program::exit_via_sigint()
        } else {
            status
        };
        program::exit_js_process(i32::from(status));
    }
    #[cfg(all(
        any(target_os = "macos", target_os = "linux"),
        any(target_arch = "aarch64", target_arch = "x86_64"),
    ))]
    crash::detach();
    drop(interp);
    if program::unhandled_keyboard_interrupt() {
        return ExitCode::from(program::exit_via_sigint());
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    if vm::js_runtime::pool_work_in_flight() {
        let _ = io::stdout().flush();
        let _ = io::stderr().flush();
        // SAFETY: the interpreter has finalized. libc exit would join libuv's workers and
        // hang if a request was left blocked, for example opening an unread FIFO.
        unsafe { pal::exit_immediately(status) };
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
/// (`--dump=live`). A `TypeScript`/`JavaScript` file ([`TS_EXTENSIONS`]) is compiled by the
/// `ts` crate; its errors keep their line.
fn dump_bytecode(raw: &[u8], filename: &str, live: bool) -> Result<String, SyntaxError> {
    let code = if is_ts_or_js(filename) {
        let source = std::str::from_utf8(raw).map_err(|_| {
            SyntaxError::new(
                SyntaxErrorKind::Syntax,
                "source is not valid UTF-8",
                0,
                Span::default(),
            )
        })?;
        ts::compile_module(source, filename, &ts::JsxOptions::default()).map_err(|error| {
            let error = error.into_diagnostic();
            SyntaxError::new(
                SyntaxErrorKind::Syntax,
                error.message,
                error.line,
                Span::default(),
            )
        })?
    } else {
        let source = lex::decode(raw)?;
        let mut ast = parse::parse(&source, Mode::Module)?;
        let symbols = symtable::build(&mut ast)?;
        compile(&ast, &symbols, filename)?
    };
    Ok(if live {
        dump_live(&code)
    } else {
        disassemble(&code)
    })
}

/// Whether `filename` has one of [`TS_EXTENSIONS`], in any ASCII case.
fn is_ts_or_js(filename: &str) -> bool {
    Path::new(filename)
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            TS_EXTENSIONS
                .iter()
                .any(|known| extension.eq_ignore_ascii_case(known))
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

    #[test]
    fn typescript_files_dump_through_the_ts_compiler() {
        let source = b"function f(n: number): number {\n  let s = 0;\n  while (n) {\n    s += n;\n    n -= 1;\n  }\n  return s;\n}\n";
        let plain = dump_bytecode(source, "example.ts", false).expect("valid TypeScript");
        assert!(plain.contains("file=example.ts"));
        let live = dump_bytecode(source, "example.ts", true).expect("valid TypeScript");
        assert_ne!(live, plain, "the live dump adds the register sets");
        let error = dump_bytecode(b"let x = ;\n", "error.ts", false).expect_err("invalid source");
        assert_eq!(error.line, 1);
    }
}
