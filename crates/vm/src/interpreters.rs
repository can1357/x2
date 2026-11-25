//! The process's interpreters (docs/design/subinterpreters.md, ADR 0089): their registry, ids,
//! configurations and start-up records, and entering one interpreter from another on the
//! calling OS thread.
//!
//! **One `VmThread` per interpreter.** The interpreter a program starts in is the *main*
//! interpreter (id 0); `_interpreters.create` makes subinterpreters (ids 1, 2, …, never reused),
//! each a boxed [`VmThread`] with its own heap, types, modules and GIL. The registry owns them
//! until [`destroy`] or the main interpreter's exit ([`record_startup`] registers that hook).
//! Each registry entry also remembers its *root*, the main interpreter whose program created it
//! directly or through other subinterpreters, so independent embedded interpreters of one
//! process (the test harnesses) each see only their own family.
//!
//! **Entering.** [`enter`] releases the caller's GIL (`allow_threads`: the call is a release
//! point for the caller), takes the target's GIL with the calling OS thread's state in the target
//! (its main state when this thread created it, else a new foreign state), runs the body, and
//! undoes all of it. One entry per interpreter at a time.

use core::ptr::NonNull;
use core::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use abi::{Thread, Value};
use objects::{Exc, PyResult, Rt};

use crate::gil;
use crate::program::{self, Invocation};
use crate::registry::StateKey;
use crate::state::{Interpreter, VmThread};
use crate::threads::{StopKind, StopSignal, ThreadKind, ThreadState};

/// `_interpreters.WHENCE_UNKNOWN`.
pub const WHENCE_UNKNOWN: i64 = 0;
/// `_interpreters.WHENCE_RUNTIME`: the main interpreter.
pub const WHENCE_RUNTIME: i64 = 1;
/// `_interpreters.WHENCE_LEGACY_CAPI`: `Py_NewInterpreter`.
pub const WHENCE_LEGACY_CAPI: i64 = 2;
/// `_interpreters.WHENCE_CAPI`: `Py_NewInterpreterFromConfig`.
pub const WHENCE_CAPI: i64 = 3;
/// `_interpreters.WHENCE_XI`: the cross-interpreter C API.
pub const WHENCE_XI: i64 = 4;
/// `_interpreters.WHENCE_STDLIB`: `_interpreters.create`.
pub const WHENCE_STDLIB: i64 = 5;

/// The `gil` field of an interpreter configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GilMode {
    /// `'default'`.
    Default,
    /// `'shared'`: share the main interpreter's GIL (reported; x2 gives every interpreter its
    /// own, ADR 0089).
    Shared,
    /// `'own'`.
    Own,
}

impl GilMode {
    /// The mode's name in a config namespace.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Shared => "shared",
            Self::Own => "own",
        }
    }

    /// The mode named `name`.
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "default" => Some(Self::Default),
            "shared" => Some(Self::Shared),
            "own" => Some(Self::Own),
            _ => None,
        }
    }
}

/// CPython's `PyInterpreterConfig`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "the fields are CPython's PyInterpreterConfig flags"
)]
pub struct Config {
    /// `use_main_obmalloc`.
    pub use_main_obmalloc: bool,
    /// `allow_fork`.
    pub allow_fork: bool,
    /// `allow_exec`.
    pub allow_exec: bool,
    /// `allow_threads`.
    pub allow_threads: bool,
    /// `allow_daemon_threads`.
    pub allow_daemon_threads: bool,
    /// `check_multi_interp_extensions`.
    pub check_multi_interp_extensions: bool,
    /// `gil`.
    pub gil: GilMode,
}

impl Config {
    /// `'isolated'` (`_PyInterpreterConfig_INIT`): what a subinterpreter without a registry
    /// entry reports.
    pub const ISOLATED: Self = Self {
        use_main_obmalloc: false,
        allow_fork: false,
        allow_exec: false,
        allow_threads: true,
        allow_daemon_threads: false,
        check_multi_interp_extensions: true,
        gil: GilMode::Own,
    };

    /// What `get_config(0)` reports for the main interpreter.
    pub const MAIN: Self = Self {
        use_main_obmalloc: true,
        allow_fork: true,
        allow_exec: true,
        allow_threads: true,
        allow_daemon_threads: true,
        check_multi_interp_extensions: false,
        gil: GilMode::Own,
    };
}

/// x2's native modules that CPython builds single-phase or marks
/// `Py_MOD_MULTIPLE_INTERPRETERS_NOT_SUPPORTED`: refused in subinterpreters that check
/// extensions.
const NOT_SUPPORTED_IN_SUBINTERPRETERS: &[&str] = &[
    "_curses",
    "_curses_panel",
    "_suggestions",
    "_tkinter",
    "_tracemalloc",
    "readline",
];

/// x2's native modules that CPython builds without `Py_MOD_PER_INTERPRETER_GIL_SUPPORTED`:
/// also refused in subinterpreters with their own GIL.
const SHARED_GIL_ONLY: &[&str] = &["faulthandler"];

/// Raises CPython's `ImportError` for a module the running interpreter may not load.
pub fn refuse_module(rt: &mut Rt, name: &str) -> objects::Raised {
    rt.raise(
        Exc::ImportError,
        format!("module {name} does not support loading in subinterpreters"),
    )
}

/// Checks that the running interpreter may create native module `name` (CPython's
/// `_PyImport_CheckSubinterpIncompatibleExtensionAllowed` with the module's
/// `Py_mod_multiple_interpreters` slot).
///
/// # Errors
/// `ImportError` for a module CPython refuses in this subinterpreter.
pub fn check_native_module(vm: &mut VmThread, name: &str) -> PyResult<()> {
    if is_main(vm) {
        return Ok(());
    }
    let config = config_of(vm);
    let refused = checks_extensions(vm)
        && (NOT_SUPPORTED_IN_SUBINTERPRETERS.contains(&name)
            || (SHARED_GIL_ONLY.contains(&name) && config.gil == GilMode::Own));
    if refused {
        return Err(refuse_module(&mut vm.rt, name));
    }
    Ok(())
}

/// Whether a C extension module declaring `multiple` may be created in `vm`.
///
/// `multiple` is its `Py_mod_multiple_interpreters` slot (0 not supported, 1 supported, 2
/// per-interpreter GIL supported; 1 without the slot). This is CPython's `PyModule_FromDefAndSpec2` check, ADR 0113).
pub fn allows_extension(vm: &VmThread, multiple: usize) -> bool {
    if is_main(vm) {
        return true;
    }
    if !checks_extensions(vm) {
        return true;
    }
    match multiple {
        0 => false,
        2 => true,
        _ => config_of(vm).gil != GilMode::Own,
    }
}

/// `_imp._override_multi_interp_extensions_check`'s value in a subinterpreter (unbound: 0).
static EXTENSIONS_OVERRIDE: StateKey = StateKey::new("interpreters.extensions_override");

/// The extension check override of `vm`: -1 never check, 1 always check, 0 its configuration.
fn extensions_override(vm: &VmThread) -> i64 {
    let value = vm.state(&EXTENSIONS_OVERRIDE);
    if value.is_int() { value.as_int() } else { 0 }
}

/// Sets `vm`'s extension check override (CPython's
/// `_imp._override_multi_interp_extensions_check`) and returns the previous one.
///
/// # Panics
/// When `value` is outside the immediate int range (callers pass a C `int`).
pub fn override_extensions_check(vm: &mut VmThread, value: i64) -> i64 {
    let previous = extensions_override(vm);
    vm.set_state(
        &EXTENSIONS_OVERRIDE,
        Value::int(value).expect("C int override"),
    );
    previous
}

/// Whether `vm` refuses extensions incompatible with subinterpreters (CPython's
/// `check_multi_interp_extensions`: the override if set, else the configuration).
pub fn checks_extensions(vm: &VmThread) -> bool {
    match extensions_override(vm) {
        0 => config_of(vm).check_multi_interp_extensions,
        value => value > 0,
    }
}

/// The interpreter id of a subinterpreter's `VmThread` (unbound in a main interpreter).
static ID: StateKey = StateKey::new("interpreters.id");

/// Live poll and wait-word addresses of an attached [`ActiveEntry`].
///
/// Published under [`REGISTRY`] only after the `ThreadState` is allocated and cleared under
/// [`REGISTRY`] before [`crate::threads::finish`] frees it, so reading them under [`REGISTRY`]
/// is sound.
#[derive(Clone, Copy)]
struct LiveTarget {
    /// Exposed address of the entering thread's `Thread::poll` (`AtomicU32`).
    poll: usize,
    /// Exposed address of the entering thread's `ThreadState::wake` (`WaitWord`).
    wake: usize,
}

/// One active [`enter`] call into a subinterpreter, oldest first.
struct ActiveEntry {
    /// Unique token identifying this entry so teardown removes only itself.
    token: u64,
    /// Shared interrupt flag and lazy wake pipe (`StopKind::KeyboardInterrupt`).
    stop: Arc<StopSignal>,
    /// Present while the thread is attached to the target interpreter.
    live: Option<LiveTarget>,
}

/// A subinterpreter owned by the registry.
struct Entry {
    /// Its id.
    id: i64,
    /// The boxed interpreter, as an exposed address.
    vm: usize,
    /// The main interpreter whose family it belongs to (its address).
    root: usize,
    /// How it was created (`WHENCE_*`).
    whence: i64,
    /// Its configuration.
    config: Config,
    /// Some thread runs it now ([`enter`]).
    running: bool,
    /// Active [`enter`] calls targeting this interpreter, earliest first.
    active: Vec<ActiveEntry>,
    /// `incref`/`decref` count.
    refs: i64,
    /// The last `decref` destroys it (`create(reqrefs=True)`, `incref(implieslink=True)`).
    requires_ref: bool,
    /// The start-up record it was made from, for interpreters it creates.
    startup: Option<Invocation>,
    /// Its GIL (readable without touching the interpreter, which may be freed).
    gil: Arc<gil::Gil>,
}

/// The process's interpreters.
struct Registry {
    /// The id the next subinterpreter gets.
    next_id: i64,
    /// Monotonic token for [`ActiveEntry`] registration.
    next_entry_token: u64,
    /// Subinterpreters, oldest first.
    entries: Vec<Entry>,
    /// Start-up records of main interpreters, by interpreter address.
    startups: Vec<(usize, Invocation)>,
}

/// The registry; held only for short bookkeeping, never while Python runs.
static REGISTRY: Mutex<Registry> = Mutex::new(Registry {
    next_id: 1,
    next_entry_token: 1,
    entries: Vec::new(),
    startups: Vec::new(),
});

/// What the embedder runs on every interpreter it did not start itself (the CLI installs the
/// JIT).
static NEW_INTERPRETER_HOOK: OnceLock<fn(&mut VmThread)> = OnceLock::new();

/// The registry, also after a thread panicked while holding it.
fn registry() -> MutexGuard<'static, Registry> {
    REGISTRY.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What a lookup of an interpreter id found.
#[derive(Clone, Copy, Debug)]
pub struct Info {
    /// The id.
    pub id: i64,
    /// How it was created (`WHENCE_*`).
    pub whence: i64,
    /// Its configuration.
    pub config: Config,
    /// Whether a thread runs it (the main interpreter always runs).
    pub running: bool,
}

/// Why an interpreter could not be entered or destroyed.
#[derive(Debug)]
pub enum EnterError {
    /// No interpreter has the id.
    NotFound,
    /// A thread runs it already.
    Running,
    /// It is the caller.
    Current,
    /// The calling OS thread could not get a thread state in it (the message says why).
    Thread(String),
}

/// Why [`interrupt`] could not target an interpreter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InterruptError {
    /// No interpreter of the caller's family has the id.
    NotFound,
    /// The id names the caller's own interpreter.
    Current,
}

/// Registers what the embedder runs on interpreters created at run time ([`create`]); the
/// first registration wins.
pub fn set_new_interpreter_hook(hook: fn(&mut VmThread)) {
    let _ = NEW_INTERPRETER_HOOK.set(hook);
}

/// Runs the embedder's hook ([`set_new_interpreter_hook`]) on `vm`, if one is registered.
pub fn run_new_interpreter_hook(vm: &mut VmThread) {
    if let Some(hook) = NEW_INTERPRETER_HOOK.get() {
        hook(vm);
    }
}

/// The interpreter id of `vm`: 0 for a main interpreter.
pub fn id_of(vm: &VmThread) -> i64 {
    id_of_interpreter(vm.interpreter())
}

/// Interpreter identity readable by a GIL-protected inspector.
pub fn id_of_interpreter(interpreter: &Interpreter) -> i64 {
    let id = interpreter.state(&ID);
    if id.is_int() { id.as_int() } else { 0 }
}

/// Whether `vm` is a main interpreter (it was not created by [`create`]).
pub fn is_main(vm: &VmThread) -> bool {
    id_of(vm) == 0
}

/// The configuration `vm` was created with ([`Config::MAIN`] for a main interpreter).
pub fn config_of(vm: &VmThread) -> Config {
    let id = id_of(vm);
    if id == 0 {
        return Config::MAIN;
    }
    registry()
        .entries
        .iter()
        .find(|entry| entry.id == id)
        .map_or(Config::ISOLATED, |entry| entry.config)
}

/// The main interpreter `vm` belongs to (its address).
fn root_of(registry: &Registry, vm: &VmThread) -> usize {
    let id = id_of(vm);
    if id == 0 {
        // Exposed: `enter_main` attaches to a main interpreter by this address.
        return vm.interpreter_ptr().expose_provenance();
    }
    registry
        .entries
        .iter()
        .find(|entry| entry.id == id)
        .map_or(0, |entry| entry.root)
}

/// Records the start-up of a main interpreter (`program::configure`), which interpreters it
/// creates copy, and registers its exit-time destruction of the subinterpreters left.
///
/// Subinterpreters receive their record from [`create`].
pub fn record_startup(vm: &mut VmThread, invocation: &Invocation) {
    if !is_main(vm) {
        return;
    }
    let address = vm.interpreter_ptr().addr();
    {
        let mut registry = registry();
        registry.startups.retain(|(owner, _)| *owner != address);
        registry.startups.push((address, invocation.clone()));
    }
    vm.at_exit(destroy_remaining);
    vm.at_teardown(forget_startup);
}

/// Drops a main interpreter's start-up record when it ends.
fn forget_startup(vm: &mut VmThread) {
    let address = vm.interpreter_ptr().addr();
    registry().startups.retain(|(owner, _)| *owner != address);
}

/// The start-up record of `vm`, when it has one.
pub fn startup_of(vm: &VmThread) -> Option<Invocation> {
    let registry = registry();
    let id = id_of(vm);
    if id == 0 {
        let address = vm.interpreter_ptr().addr();
        return registry
            .startups
            .iter()
            .find(|(owner, _)| *owner == address)
            .map(|(_, invocation)| invocation.clone());
    }
    registry
        .entries
        .iter()
        .find(|entry| entry.id == id)
        .and_then(|entry| entry.startup.clone())
}

/// The subinterpreters of `main`'s family, newest first, with their addresses and GILs.
///
/// For the remote-debugging inspector (ADR 0122): an address may be read only while its GIL
/// is held through [`gil::Gil::inspect`], which refuses once the interpreter is freed (its
/// drop retires the GIL first).
pub fn subinterpreters(main: &Interpreter) -> Vec<(usize, Arc<gil::Gil>)> {
    let root = core::ptr::from_ref(main).addr();
    registry()
        .entries
        .iter()
        .rev()
        .filter(|entry| entry.root == root)
        .map(|entry| (entry.vm, Arc::clone(&entry.gil)))
        .collect()
}

/// `(id, whence)` of every interpreter of `vm`'s family, the main interpreter first.
pub fn list(vm: &VmThread) -> Vec<(i64, i64)> {
    let registry = registry();
    let root = root_of(&registry, vm);
    let mut all = vec![(0, WHENCE_RUNTIME)];
    all.extend(
        registry
            .entries
            .iter()
            .filter(|entry| entry.root == root)
            .map(|entry| (entry.id, entry.whence)),
    );
    all
}

/// The interpreter `id` of `vm`'s family.
pub fn lookup(vm: &VmThread, id: i64) -> Option<Info> {
    if id == 0 {
        return Some(Info {
            id,
            whence: WHENCE_RUNTIME,
            config: Config::MAIN,
            running: true,
        });
    }
    let registry = registry();
    let root = root_of(&registry, vm);
    registry
        .entries
        .iter()
        .find(|entry| entry.id == id && entry.root == root)
        .map(|entry| Info {
            id,
            whence: entry.whence,
            config: entry.config,
            running: entry.running,
        })
}

/// `_interpreters.incref`: one more reference to `id`; with `implies_link` the last `decref`
/// destroys it. False when `id` is unknown.
pub fn incref(vm: &VmThread, id: i64, implies_link: bool) -> bool {
    if id == 0 {
        return true;
    }
    let mut registry = registry();
    let root = root_of(&registry, vm);
    let Some(entry) = registry
        .entries
        .iter_mut()
        .find(|entry| entry.id == id && entry.root == root)
    else {
        return false;
    };
    if implies_link {
        entry.requires_ref = true;
    }
    entry.refs += 1;
    true
}

/// `_interpreters.decref`: one reference less to `id`; destroys it when that was the last one
/// of an interpreter that requires references (CPython's `_PyInterpreterState_IDDecref`).
///
/// `Ok(false)` when `id` is unknown.
///
/// # Errors
/// As [`destroy`] when the interpreter had to be destroyed.
pub fn decref(caller: &mut VmThread, id: i64) -> Result<bool, EnterError> {
    if id == 0 {
        return Ok(true);
    }
    let destroy_now = {
        let mut registry = registry();
        let root = root_of(&registry, caller);
        let Some(entry) = registry
            .entries
            .iter_mut()
            .find(|entry| entry.id == id && entry.root == root)
        else {
            return Ok(false);
        };
        let previous = entry.refs;
        entry.refs -= 1;
        previous == 1 && entry.requires_ref && !entry.running
    };
    if destroy_now {
        destroy(caller, id)?;
    }
    Ok(true)
}

/// Creates a subinterpreter with `config` from `caller`'s start-up record and returns its id.
///
/// `init` runs on the new interpreter with its GIL held, its start-up record (a copy of the
/// caller's, `None` for an interpreter started without one) and nothing installed yet; it
/// installs builtins and runs the start-up. The caller's GIL is released meanwhile. With
/// `requires_ref` the interpreter is destroyed by its last `decref`.
///
/// # Errors
/// `"sub-interpreter creation failed"` for a configuration with its own allocator that does not
/// check extensions (the id is used up, as in CPython); the text of the start-up error or of
/// the exception `init` left in the new interpreter (which is then destroyed).
pub fn create<F>(
    caller: &mut VmThread,
    config: Config,
    whence: i64,
    requires_ref: bool,
    init: F,
) -> Result<i64, String>
where
    F: FnOnce(&mut VmThread, Option<&Invocation>) -> Result<(), String> + Send,
{
    let budget = caller.rt.native_stack_budget();
    let vm_config = *caller.config();
    let startup = startup_of(caller).map(|mut invocation| {
        invocation.record_file = None;
        invocation
    });
    let (id, root) = {
        let mut registry = registry();
        let id = registry.next_id;
        registry.next_id += 1;
        (id, root_of(&registry, caller))
    };
    // CPython's `init_interp_settings`: a separate allocator cannot host single-phase modules.
    if !config.use_main_obmalloc && !config.check_multi_interp_extensions {
        return Err("sub-interpreter creation failed".to_owned());
    }
    let record = startup.clone();
    let made = caller.allow_threads(move || {
        let previous = gil::current_thread_state();
        let mut child = match Interpreter::new(vm_config) {
            Ok(child) => child,
            Err(error) => {
                gil::set_current_thread_state(previous);
                return Err(error.to_string());
            }
        };
        let context = child.main_context_mut();
        context.rt.anchor_native_stack(budget);
        context.set_state(&ID, Value::int(id).expect("interpreter ids stay small"));
        let outcome = init(context, record.as_ref());
        let gil = Arc::clone(child.gil());
        let main = child.threads().main();
        let result = match outcome {
            Ok(()) => Ok((Box::into_raw(child).expose_provenance(), Arc::clone(&gil))),
            Err(message) => {
                drop(child);
                Err(message)
            }
        };
        gil.release(main, false);
        gil::set_current_thread_state(previous);
        result
    })?;
    let (made, made_gil) = made;
    registry().entries.push(Entry {
        id,
        vm: made,
        root,
        whence,
        config,
        running: false,
        active: Vec::new(),
        refs: 0,
        requires_ref,
        startup,
        gil: made_gil,
    });
    Ok(id)
}

/// Keeps an attached [`ActiveEntry`] registered only while its `ThreadState` is live.
struct ActiveGuard<'a> {
    id: i64,
    token: u64,
    vm: &'a mut VmThread,
}

impl Drop for ActiveGuard<'_> {
    fn drop(&mut self) {
        detach_entry(self.id, self.token);
        self.vm.clear_stop_request(StopKind::KeyboardInterrupt);
    }
}

/// Runs `body` in interpreter `id` of `caller`'s family on the calling OS thread
/// (docs/design/subinterpreters.md §8) and returns its result.
///
/// The caller must not hold references into its own heap across the call that it does not
/// root: the call is a release point for the caller (another of its threads may run and
/// collect). `body` runs with the target's GIL held and must leave nothing in the target that
/// refers to the caller. It runs on a thread state made for the call and ended after it, as
/// CPython's `_PyXI_Enter` makes one: context variables, thread-local data and the exception
/// state do not carry over from one call to the next.
///
/// # Errors
/// [`EnterError::NotFound`] for an unknown id, [`EnterError::Running`] when a thread runs it
/// already (the main interpreter always runs), [`EnterError::Thread`] when no thread state
/// could be made for the calling OS thread.
pub fn enter<R, F>(caller: &mut VmThread, id: i64, body: F) -> Result<R, EnterError>
where
    R: Send,
    F: FnOnce(&mut VmThread) -> R + Send,
{
    let (target, token, stop) = claim_enter(caller, id)?;
    let budget = caller.rt.native_stack_budget();
    let result = caller.allow_threads(move || {
        // SAFETY: the registry owns the target and does not free it while it is claimed.
        unsafe {
            attached(
                target,
                budget,
                |vm, state| {
                    vm.set_stop_request(StopKind::KeyboardInterrupt, Some(Arc::clone(&stop)));
                    let live = LiveTarget {
                        poll: core::ptr::from_ref(vm.rt.th.poll_word()).expose_provenance(),
                        wake: core::ptr::from_ref(&(*state.as_ptr()).wake).expose_provenance(),
                    };
                    attach_entry(id, token, live);
                    if stop.is_pending() {
                        vm.rt.th.request_poll(Thread::POLL_ASYNC_EXC);
                    }
                    let guard = ActiveGuard { id, token, vm };
                    body(guard.vm)
                },
                Attach::Fresh,
            )
        }
    });
    unclaim_enter(id, token);
    result
}

/// Raises `KeyboardInterrupt` in the thread running the outermost active [`enter`] call in
/// interpreter `id` (ADR 0206); returns `Ok(true)` if a running thread was signalled, or
/// `Ok(false)` if the interpreter is idle (leaving nothing pending for a later entry).
///
/// # Errors
/// [`InterruptError::Current`] when `id` is the caller's own interpreter;
/// [`InterruptError::NotFound`] when no interpreter of the caller's family has `id`.
pub fn interrupt(caller: &VmThread, id: i64) -> Result<bool, InterruptError> {
    if id == id_of(caller) {
        return Err(InterruptError::Current);
    }
    if id == 0 {
        // The main interpreter is not entered through `_interpreters.exec`/`call`; its
        // interruption remains SIGINT.
        return Ok(false);
    }
    let registry = registry();
    let root = root_of(&registry, caller);
    let entry = registry
        .entries
        .iter()
        .find(|entry| entry.id == id && entry.root == root)
        .ok_or(InterruptError::NotFound)?;
    let Some(active) = entry.active.first() else {
        return Ok(false);
    };
    active.stop.trigger();
    if let Some(live) = active.live {
        // SAFETY: `live` is published after `ThreadState` allocation and removed under
        // `REGISTRY` before `threads::finish` frees it; we hold `REGISTRY` here.
        unsafe {
            let poll = &*core::ptr::with_exposed_provenance::<AtomicU32>(live.poll);
            poll.fetch_or(Thread::POLL_ASYNC_EXC, Ordering::Release);
            let wake = &*core::ptr::with_exposed_provenance::<gil::WaitWord>(live.wake);
            gil::wake_signal(wake);
        }
    }
    Ok(true)
}

/// Runs `body` in the main interpreter of `caller`'s family on the calling OS thread, as
/// CPython's `switch_to_main_interpreter` does for an extension's init function (ADR 0113).
///
/// The main interpreter is not claimed: its own threads keep running and the body waits for
/// its GIL like any of them. An OS thread that already runs the main interpreter further out
/// (the main thread inside `_interpreters.exec`) re-enters it with its own thread state. The
/// rules of [`enter`] apply.
///
/// # Errors
/// [`EnterError::Current`] when `caller` is the main interpreter (the caller runs `body`
/// itself), [`EnterError::NotFound`] when its main interpreter is unknown,
/// [`EnterError::Thread`] when no thread state could be made for the calling OS thread.
pub fn enter_main<R, F>(caller: &mut VmThread, body: F) -> Result<R, EnterError>
where
    R: Send,
    F: FnOnce(&mut VmThread) -> R + Send,
{
    if is_main(caller) {
        return Err(EnterError::Current);
    }
    let target = root_of(&registry(), caller);
    if target == 0 {
        return Err(EnterError::NotFound);
    }
    let budget = caller.rt.native_stack_budget();
    caller.allow_threads(move || {
        // SAFETY: a main interpreter outlives its subinterpreters (it destroys them before it
        // ends), so it is live while `caller` runs; its address was exposed by `root_of`.
        unsafe { attached(target, budget, |vm, _| body(vm), Attach::Reuse) }
    })
}

/// Marks interpreter `id` as running and returns its address.
fn claim(caller: &VmThread, id: i64) -> Result<usize, EnterError> {
    if id == 0 {
        return Err(EnterError::Running);
    }
    let mut registry = registry();
    let root = root_of(&registry, caller);
    let entry = registry
        .entries
        .iter_mut()
        .find(|entry| entry.id == id && entry.root == root)
        .ok_or(EnterError::NotFound)?;
    if entry.running {
        return Err(EnterError::Running);
    }
    entry.running = true;
    Ok(entry.vm)
}

/// Claims interpreter `id` for [`enter`] and registers an active entry for [`interrupt`].
fn claim_enter(caller: &VmThread, id: i64) -> Result<(usize, u64, Arc<StopSignal>), EnterError> {
    if id == 0 {
        return Err(EnterError::Running);
    }
    let mut registry = registry();
    let root = root_of(&registry, caller);
    let token = registry.next_entry_token;
    registry.next_entry_token += 1;
    let entry = registry
        .entries
        .iter_mut()
        .find(|entry| entry.id == id && entry.root == root)
        .ok_or(EnterError::NotFound)?;
    if entry.running {
        return Err(EnterError::Running);
    }
    entry.running = true;
    let stop = Arc::new(StopSignal::new(StopKind::KeyboardInterrupt));
    entry.active.push(ActiveEntry {
        token,
        stop: Arc::clone(&stop),
        live: None,
    });
    Ok((entry.vm, token, stop))
}

/// Publishes the live poll and wake-word addresses of an active [`enter`] once attached.
fn attach_entry(id: i64, token: u64, live: LiveTarget) {
    if let Some(entry) = registry().entries.iter_mut().find(|entry| entry.id == id)
        && let Some(active) = entry.active.iter_mut().find(|active| active.token == token)
    {
        active.live = Some(live);
    }
}

/// Removes an active [`enter`] before its `ThreadState` is freed.
fn detach_entry(id: i64, token: u64) {
    if let Some(entry) = registry().entries.iter_mut().find(|entry| entry.id == id) {
        entry.active.retain(|active| active.token != token);
    }
}

/// Clears the running mark [`claim_enter`] set (and removes any unattached entry on failure).
fn unclaim_enter(id: i64, token: u64) {
    if let Some(entry) = registry().entries.iter_mut().find(|entry| entry.id == id) {
        entry.active.retain(|active| active.token != token);
        entry.running = false;
    }
}

/// Clears the running mark [`claim`] set.
fn unclaim(id: i64) {
    if let Some(entry) = registry().entries.iter_mut().find(|entry| entry.id == id) {
        entry.running = false;
    }
}

/// The thread state [`attached`] runs its body on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Attach {
    /// A new one, ended afterwards.
    Fresh,
    /// The calling OS thread's existing one in the interpreter, else a new one ended afterwards.
    Reuse,
    /// As [`Self::Reuse`], for a body that consumes the interpreter: it returns with the
    /// interpreter freed (its thread states with it), so only the GIL and the TLS are restored.
    Ending,
}

/// Attaches the calling OS thread to the interpreter at `target`, runs `body` with the GIL held
/// and the thread state it runs (chosen by `mode`), and detaches.
///
/// # Safety
/// `target` is the address of a live boxed `VmThread` no other OS thread enters through this
/// module meanwhile; the caller does not hold another interpreter's GIL.
unsafe fn attached<R>(
    target: usize,
    budget: usize,
    body: impl FnOnce(&mut VmThread, NonNull<ThreadState>) -> R,
    mode: Attach,
) -> Result<R, EnterError> {
    let raw = core::ptr::with_exposed_provenance_mut::<Interpreter>(target);
    // SAFETY: caller contract: the interpreter is live; its GIL and main state never change
    // after creation, so reading them before taking the GIL is sound.
    let (gil, main) = unsafe { (Arc::clone((*raw).gil()), (*raw).threads().main()) };
    let previous = gil::current_thread_state();
    gil.take(main);
    // SAFETY: the GIL is held; the interpreter and any registered blocks are live.
    let interpreter = unsafe { &mut *raw };
    let mut existing = None;
    if mode != Attach::Fresh {
        let ident = crate::threads::current_ident();
        let mut state = interpreter.threads().head();
        while !state.is_null() {
            // SAFETY: registered blocks are live under the GIL.
            unsafe {
                if (*state).ident() == ident {
                    existing = NonNull::new(state);
                    break;
                }
                state = (*state).next();
            }
        }
    }
    let (state, created) = if let Some(state) = existing {
        (state, false)
    } else {
        let config = *interpreter.config();
        // SAFETY: this interpreter is live and owns any new block.
        match unsafe { ThreadState::new(NonNull::new_unchecked(raw), config.thread_stack_bytes) } {
            Ok(mut fresh) => {
                fresh.kind = ThreadKind::Foreign;
                fresh.bind_current_thread(budget);
                (interpreter.register_thread(fresh), true)
            }
            Err(error) => {
                gil.release(main, false);
                gil::set_current_thread_state(previous);
                return Err(EnterError::Thread(format!(
                    "cannot map a value stack for this thread: {error}"
                )));
            }
        }
    };
    gil.replace_holder(state.as_ptr());
    // SAFETY: `state` is registered and we hold its interpreter's GIL.
    let vm = unsafe { &mut *VmThread::activate_thread(state) };
    let old_budget = vm.rt.native_stack_budget();
    vm.rt.anchor_native_stack(budget);
    let result = body(vm, state);
    if mode == Attach::Ending {
        gil.release(state.as_ptr(), false);
    } else if created {
        crate::threads::finish(vm, state, &gil);
    } else {
        vm.rt.anchor_native_stack(old_budget);
        // SAFETY: this temporary re-entry must retain the more distant original floor.
        let floor = unsafe { (*state.as_ptr()).parked_native_floor() };
        // SAFETY: the parked floor survives this scope and the context still owns its GIL.
        unsafe { VmThread::detach(core::ptr::from_mut(vm), floor) };
    }
    gil::set_current_thread_state(previous);
    Ok(result)
}

/// `_interpreters.destroy`: finalizes and frees interpreter `id` of `caller`'s family on the
/// calling OS thread (CPython's `Py_EndInterpreter`).
///
/// # Errors
/// [`EnterError::Current`] for the caller itself, [`EnterError::Running`] while a thread runs
/// it (the main interpreter always does), [`EnterError::NotFound`] for an unknown id,
/// [`EnterError::Thread`] when no thread state could be made for the calling OS thread (the
/// interpreter is kept).
pub fn destroy(caller: &mut VmThread, id: i64) -> Result<(), EnterError> {
    if id == id_of(caller) {
        return Err(EnterError::Current);
    }
    let target = claim(caller, id)?;
    let budget = caller.rt.native_stack_budget();
    let ended = caller.allow_threads(move || {
        // SAFETY: the registry owns the target and does not free it while it is claimed;
        // `end_interpreter` frees it.
        unsafe { attached(target, budget, end_interpreter, Attach::Ending) }
    });
    match ended {
        Ok(()) => {
            registry().entries.retain(|entry| entry.id != id);
            Ok(())
        }
        Err(error) => {
            unclaim(id);
            Err(error)
        }
    }
}

/// Whether other interpreters still view memory of interpreter `id` (`_interpreters`'
/// shared memoryviews), registered by [`set_viewed_check`].
static VIEWED: OnceLock<fn(i64) -> bool> = OnceLock::new();

/// Registers the check [`end_interpreter`] asks whether an ending interpreter's memory is
/// still viewed from other interpreters (once per process; later calls do nothing).
pub fn set_viewed_check(check: fn(i64) -> bool) {
    let _ = VIEWED.set(check);
}

/// Finalizes and frees a claimed subinterpreter on the thread attached to it. An interpreter
/// whose memory other interpreters still view (a shared memoryview) is finalized but never
/// freed: its heap stays mapped, as CPython leaks the objects other interpreters still
/// reference.
fn end_interpreter(vm: &mut VmThread, _state: NonNull<ThreadState>) {
    program::finalize_subinterpreter(vm);
    if VIEWED.get().is_some_and(|viewed| viewed(id_of(vm))) {
        return;
    }
    let raw = vm.interpreter_ptr();
    // SAFETY: the registry made the box with `Box::into_raw` and the interpreter is claimed,
    // so nothing else uses it; nothing uses `vm` after this.
    drop(unsafe { Box::from_raw(raw) });
}

/// The main interpreter's exit: warns about and destroys the subinterpreters of its family that
/// are left, after its `atexit` callbacks (CPython's `finalize_subinterpreters`).
fn destroy_remaining(vm: &mut VmThread) {
    let left: Vec<i64> = {
        let registry = registry();
        let root = vm.interpreter_ptr().addr();
        registry
            .entries
            .iter()
            .filter(|entry| entry.root == root && !entry.running)
            .map(|entry| entry.id)
            .collect()
    };
    if left.is_empty() {
        return;
    }
    let category = vm.rt.ty(objects::BuiltinType::RuntimeWarning).value(&vm.rt);
    if vm
        .warn(
            category,
            "remaining subinterpreters; close them with Interpreter.close()",
            0,
        )
        .is_err()
    {
        crate::traceback::write_unraisable(vm, Value::NONE);
    }
    for id in left {
        let _ = destroy(vm, id);
    }
}
