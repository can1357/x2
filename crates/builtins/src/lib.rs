//! Python builtins and native modules installed into an interpreter thread.

#![expect(
    clippy::unnecessary_wraps,
    reason = "native functions share one fallible signature, so many bodies wrap an infallible result"
)]

pub mod functions;
pub mod generics;
mod intrinsics;
mod io;
pub mod iterators;
pub mod module;
mod scope;
pub mod stdlib;
pub mod sys;

use abi::CommonConst;
use objects::{PyResult, dict};
use vm::VmThread;

/// Process inputs used to initialize interpreter arguments, imports and warning policy.
#[derive(Clone, Debug, Default)]
pub struct InstallOptions {
    /// Script path as passed on the command line, followed by the script's arguments.
    pub argv: Vec<String>,
    /// Import search path; `None` selects the script directory and bundled standard library.
    pub path: Option<Vec<String>>,
    /// Bytes-warning level: zero disables warnings, one warns, and two or more raises by default.
    pub bytes_warning: u8,
    /// Ordered `-W` filter options, before the implicit filter selected by `bytes_warning`.
    pub warnoptions: Vec<String>,
    /// `-X x2_leaves=off`: leave the `_x2_*` leaf accelerators out of the native-module table,
    /// so importing one raises `ModuleNotFoundError` ([`stdlib::register`]).
    pub leaves_off: bool,
}

/// Installs Python builtins and native modules with embedding defaults.
pub fn install(vm: &mut VmThread) -> PyResult<()> {
    install_with_options(vm, &InstallOptions::default())
}

/// Installs Python builtins and native modules with process-specific arguments.
pub fn install_with_options(vm: &mut VmThread, options: &InstallOptions) -> PyResult<()> {
    io::register_stdio_flush(vm);
    vm.rt.set_bytes_warning(options.bytes_warning);
    let modules = dict::new(&mut vm.rt)?;
    vm.set_modules(modules);
    let builtins = module::new(vm, "builtins")?;
    let namespace = vm::module::namespace(
        objects::Gc::<vm::module::Module>::downcast(builtins).expect("module"),
    );
    vm.set_builtins(namespace.value(&vm.rt));
    vm::class::install(vm)?;
    vm::callables::install(vm)?;
    vm::modules::install(vm)?;
    vm::coro::install(vm)?;
    vm::template::install(vm)?;
    module::populate(vm, builtins)?;
    sys::install(vm, options)?;
    scope::install(vm, builtins)?;
    functions::install(vm, builtins)?;
    iterators::install(vm, builtins)?;
    generics::install(vm, builtins)?;
    intrinsics::install(vm)?;
    for (name, id) in [("all", CommonConst::All), ("any", CommonConst::Any)] {
        let value = module::get(&mut vm.rt, builtins, name)?.ok_or_else(|| {
            vm.rt.raise(
                objects::Exc::SystemError,
                "builtin common constant was not installed",
            )
        })?;
        vm.set_common_const(id, value);
    }
    stdlib::register(vm, options.leaves_off);
    vm.set_warning_hook(Some(stdlib::warnings::warn));
    vm.set_sourced_warning_hook(Some(stdlib::warnings::warn_with_source));
    vm.rt.set_warning_hook(objects_warning);
    vm.set_audit_hook(Some(sys::audit));
    // Signal dispositions belong to the process: a heap image's start-up leaves them to
    // `install_process_state`.
    if !vm::image::capturing() {
        stdlib::signal::install(vm)?;
    }
    stdlib::codecs::install_hooks(vm);
    sys::refresh_builtin_module_names(vm)?;
    vm::import::install_sys_import_hooks(vm)?;
    io::install(vm, builtins)?;
    stdlib::warnings::initialize_options(vm)?;
    vm::import::freeze_builtin_modules(vm)?;
    Ok(())
}

/// The process-bound part of the start-up, which a heap image (ADR 0213) of `profile`
/// cannot hold and which [`install_with_options`] leaves out while [`vm::image::capturing`]
/// (or [`detach_process_state`] takes out): run on an interpreter restored from an image
/// (and on one an image was captured from) before it runs any code. Installs the
/// process-wide records (the original `super.__init__`, the extension suffixes, the locale,
/// direct-stdio and line-editor hooks), `sys.argv` and `sys.orig_argv`, for the `Base`
/// profile `sys.path`, `posix.environ` (when `os` is loaded), the signal handlers and
/// `_signal`'s state, and the standard streams.
///
/// # Errors
/// As [`install_with_options`].
pub fn install_process_state(
    vm: &mut VmThread,
    options: &InstallOptions,
    profile: vm::image::Profile,
) -> PyResult<()> {
    vm::class::restore_process_state(vm);
    sys::install_process_state(vm, options, profile)?;
    stdlib::posix::refill_environ(vm)?;
    stdlib::signal::install(vm)?;
    io::install_process_state(vm)
}

/// Takes the process's environment out of a start-up built for a heap image, right before
/// the capture or comparison (ADR 0213): empties `posix.environ` (and so `os.environ`) in
/// place; [`install_process_state`] fills it again.
///
/// # Errors
/// An allocation failure.
pub fn detach_process_state(vm: &mut VmThread) -> PyResult<()> {
    stdlib::posix::detach_environ(vm)
}

fn objects_warning(
    rt: &mut objects::Rt,
    category: abi::Value,
    message: &str,
    stacklevel: usize,
) -> PyResult<()> {
    // SAFETY: objects runs under this interpreter; the published Python frame already
    // identifies the operation that warned, so no extra stack-level adjustment is needed.
    let vm = unsafe { VmThread::from_rt(rt) };
    stdlib::warnings::warn(vm, category, message, stacklevel)
}
