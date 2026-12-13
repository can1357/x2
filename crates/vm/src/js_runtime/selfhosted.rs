//! Calls into `internal:es-builtins` (`lib/ts/internal/es-builtins.ts`), the self-hosted
//! ECMAScript algorithms: the generic `Array.prototype` methods for receivers that are not
//! arrays (or whose species is not `Array`), `Object.groupBy` and `Array.fromAsync`. The natives that delegate here run JS, so they carry no `NativeSig`.

use abi::Value;
use compiler::CodeFlags;
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::{Gc, MethodDef, PyResult, Rt, attribute, call, descr};
use crate::code::{Code, CodeReplace, JitPolicy};
use crate::function::{self, Function, FunctionField};
use crate::jit_api;

use super::{int_value, library, name, state_rt, vm_of, weak_collections};
use crate::registry::StateKey;

pub(super) mod arrays;

/// The loaded `internal:es-builtins` module.
static MODULE: StateKey = StateKey::new("js.internal.es_builtins");

/// A trusted library body whose loop and callback are ordinary bytecode frames.
/// The native wrapper owns spec validation/setup; the loop owns iteration state,
/// so a side exit cannot replay a callback which has already run.
pub(super) struct CallbackKernel {
    module: &'static str,
    export: &'static str,
    template: StateKey,
    sites: StateKey,
    helpers: bool,
    loop_budget: u16,
}

impl CallbackKernel {
    pub(super) const fn new(module: &'static str, export: &'static str) -> Self {
        Self { module, export, template: StateKey::new(export), sites: StateKey::new(export), helpers: false, loop_budget: u16::MAX }
    }

    /// Array kernels are memoized and bounded by a length snapshot. They can
    /// warm in a fraction of an ordinary JS loop's baseline-to-trace budget.
    pub(super) const fn array(module: &'static str, export: &'static str) -> Self {
        Self { loop_budget: crate::state::DEFAULT_JIT_HOTLOOP, ..Self::new(module, export) }
    }

    pub(super) const fn with_helpers(module: &'static str, export: &'static str) -> Self {
        Self { helpers: true, ..Self::new(module, export) }
    }

    /// Select before any callback is invoked. A native decline is an ordinary
    /// routing decision, never a request to retry partially executed guest code.
    pub(super) fn select(&'static self, rt: &mut Rt, callback: Value, this_arg: Value, work: usize) -> PyResult<Option<SelectedKernel>> {
        let vm = vm_of(rt);
        let tracing = vm.config().jit;
        let array_kernel = self.loop_budget != u16::MAX;
        let baseline = array_kernel && !matches!(vm.config().baseline, crate::state::Baseline::Off);
        if !vm.config().hot || !(tracing || baseline) || vm.jit_engine_ptr().is_none() {
            return Ok(None);
        }
        let threshold = vm.config().jit_hotloop.max(1).min(self.loop_budget);
        // An array traversal longer than a window body unrolls takes its kernel: the site's
        // reuse (below) amortizes the kernel's loop trace, which a traversal of a few dozen
        // items pays back as well as a long one; a native loop calls the callback per item.
        let minimum = if array_kernel { super::protos::WINDOW_MAX + 1 } else { 4 * usize::from(threshold) };
        if !eligible_callback(rt, callback, this_arg, work, minimum) { return Ok(None); }
        if !tracing {
            // The baseline tier compiles the shared body, not a new trace tree
            // for each site. Its bytecode-to-bytecode calls keep callback frames
            // in the same driver activation, even when the callback is cold.
            return self.fallback(rt, baseline);
        }
        let fn_code = Gc::<Function>::exact(callback).expect("eligible callback").code();
        let key = fn_code.value(rt);
        let Some(frame) = vm_of(rt).python_frames().next() else { return Ok(None); };
        let caller = frame.function.code();
        let Some(pc) = caller.offset_of(frame.pc) else { return Ok(None); };
        if caller.jit_policy().contains(JitPolicy::NATIVE_BUILTIN) { return Ok(None); }
        let caller_key = caller.value(rt);
        let pc_key = int_value(i64::from(pc));

        // Neither caller nor callback is kept alive by this cache. A site
        // admits at most two distinct live callback codes; the third takes the
        // native path without growing another trace tree. Closures with the same
        // code share the clone, but pass their actual captures on each call.
        let mut outer = state_rt(rt, &self.sites);
        if outer.is_unbound() {
            outer = weak_collections::new_map(rt)?;
            vm_of(rt).set_state(&self.sites, outer);
        }
        let sites = if let Some(sites) = weak_collections::trusted_get(outer, caller_key) {
            Gc::<Dict>::exact(sites).expect("kernel call-site table")
        } else {
            let sites = dict::with_capacity(rt, 1)?;
            weak_collections::put(rt, outer, caller_key, sites.value(rt))?;
            sites
        };
        let arms = if let Some(arms) = dict::lookup_fast(rt, sites, pc_key).flatten() { arms } else {
            let arms = weak_collections::new_map(rt)?;
            dict::setitem(rt, sites, pc_key, arms)?;
            arms
        };
        let state = match weak_collections::trusted_get(arms, key) {
            Some(value) if value == Value::FALSE => return self.fallback(rt, baseline),
            Some(value) if value.is_list() => Gc::<List>::exact(value).expect("kernel trial state"),
            seen => {
                if seen.is_none() {
                    if weak_collections::trusted_len(arms) >= 2 {
                        return self.fallback(rt, baseline);
                    }
                    if work < 32 * usize::from(threshold)
                        || (!self.helpers && fn_code.callback_has_calls())
                    {
                        // Medium traversals need reuse to amortize compilation. Even
                        // a short callback with calls can invoke cold, unbounded
                        // initialization: warm its callees on the ordinary driver.
                        weak_collections::put(rt, arms, key, Value::TRUE)?;
                        return Ok(None);
                    }
                }
                let (function, scope) = self.specialize(rt)?;
                if !self.helpers && let [_] = scope.loops() && !vm_of(rt).config().jit_stress {
                    // Warm inside private array bodies: even a reused callback
                    // can start this traversal on cold work (a miss in a new
                    // per-call memo, for example). Observe the steady loop.
                    let edges = if array_kernel { Some(threshold) } else { seen.map(|_| 1) };
                    if let Some(edges) = edges {
                        // SAFETY: the prepared clone owns one hot-counter slot.
                        unsafe { *scope.hot() = crate::hot::scaled(vm_of(rt), edges) };
                    }
                }
                let state = list::from_slice(rt, &[function, scope.value(rt), int_value(TRIAL_CALLS), int_value(0), int_value(0)])?;
                weak_collections::put(rt, arms, key, state)?;
                if vm_of(rt).config().jit_dump & crate::state::JIT_DUMP_TRACE != 0 {
                    let name = |code: Gc<Code>| Gc::<objects::string::Str>::downcast(code.qualname()).map_or_else(|| "?".into(), |s| s.to_string());
                    eprintln!("[jit] callback kernel {} at {} pc {pc}: {}", self.export, name(caller), name(fn_code));
                }
                Gc::<List>::exact(state).expect("private trial state")
            }
        };
        let field = |index| list::item_at(state, index).expect("kernel trial field");
        let mut remaining = field(2).as_int();
        let mut window = field(3).as_int();
        if remaining <= 0 && window >= REVIEW_WORK {
            let scope = Gc::<Code>::downcast(field(1)).expect("kernel code");
            let (live, entries) = coverage(vm_of(rt), scope, fn_code, self.helpers);
            let previous = field(4).as_int() as u64;
            // A single interpreter-to-trace reentry for every few steps is not
            // a sustained native loop. Account for the O(n log n) comparisons
            // of a sorting kernel, rather than treating every merge as a deopt.
            if !live || entries.saturating_sub(previous) > (window as u64 / 4).max(2) {
                if vm_of(rt).config().jit_dump & crate::state::JIT_DUMP_TRACE != 0 {
                    let tier = if baseline { "baseline" } else { "native" };
                    eprintln!("[jit] callback kernel {} pc {pc} to {tier}: covered={live}, reentries={}, work={window}", self.export, entries.saturating_sub(previous));
                }
                weak_collections::put(rt, arms, key, Value::FALSE)?;
                return self.fallback(rt, baseline);
            }
            set_trial(rt, state, 4, capped(entries));
            remaining = REVIEW_CALLS;
            window = 0;
        }
        let steps = if self.helpers { work.saturating_mul(work.ilog2() as usize + 1) } else { work };
        set_trial(rt, state, 2, (remaining - 1).max(0));
        set_trial(rt, state, 3, capped((window as u64).saturating_add(steps as u64)));
        Ok(Some(SelectedKernel(field(0))))
    }

    fn fallback(&'static self, rt: &mut Rt, baseline: bool) -> PyResult<Option<SelectedKernel>> {
        if !baseline { return Ok(None); }
        let template = self.template(rt)?;
        template.code().add_jit_policy(JitPolicy::NO_TRACE);
        Ok(Some(SelectedKernel(template.value(rt))))
    }

    fn specialize(&'static self, rt: &mut Rt) -> PyResult<(Value, Gc<Code>)> {
        if self.helpers {
            let (module, scope) = library::fresh_intrinsic(vm_of(rt), self.module)?;
            return abi::rooted(rt, 2, |rt, roots| {
                roots.set(0, module);
                roots.set(1, scope.value(rt));
                let key = name(rt, self.export)?;
                Ok((attribute::getattr(rt, roots[0], key)?, scope))
            });
        }
        // Leaf kernels call only parameters or intrinsics. Share their immutable
        // environment/metadata, but never quickened words, hot counters or anchors.
        let template = self.template(rt)?;
        let vm = vm_of(rt);
        let code = crate::code::replace(vm, template.code(), &CodeReplace::default())?;
        code.add_jit_policy(JitPolicy::NATIVE_BUILTIN);
        let cloned = function::new(vm, code, template.globals(), template.builtins())?;
        if !template.closure().is_none() { function::init_field(&vm.rt, cloned, FunctionField::Closure, template.closure()); }
        Ok((cloned.value(&vm.rt), code))
    }

    fn template(&'static self, rt: &mut Rt) -> PyResult<Gc<Function>> {
        let mut template = state_rt(rt, &self.template);
        if template.is_unbound() {
            let module = library::intrinsic(vm_of(rt), self.module)?;
            let key = name(rt, self.export)?;
            template = attribute::getattr(rt, module, key)?;
            vm_of(rt).set_state(&self.template, template);
        }
        Ok(Gc::<Function>::exact(template).expect("private bytecode export"))
    }
}

const TRIAL_CALLS: i64 = 2;
const REVIEW_CALLS: i64 = 16;
/// Items a kernel's loop must have visited since its last review before the next one judges
/// its re-entries: a loop exit becomes a side trace only after a few hundred hits (the JIT's
/// JavaScript guard warm-up), so a branchy callback over a few dozen items re-enters the loop
/// on most items of its first calls. Counted over this many items, that warm-up stays under
/// the quarter the review allows; a loop that keeps leaving at every item does not.
const REVIEW_WORK: i64 = 4096;

fn capped(n: u64) -> i64 { n.min((1 << 46) - 1) as i64 }

fn set_trial(rt: &Rt, state: Gc<List>, index: usize, n: i64) {
    // SAFETY: every state is our own private five-slot dense list.
    unsafe { list::set_item_unchecked(rt, state, index, int_value(n)) };
}

fn coverage(vm: &crate::VmThread, code: Gc<Code>, callback: Gc<Code>, children: bool) -> (bool, u64) {
    let stats = jit_api::callback_loop_coverage(vm, code, callback);
    let mut live = stats.productive;
    let mut count = stats.entries;
    if children {
        for &constant in code.consts() {
            if let Some(child) = Gc::<Code>::downcast(constant) {
                let (nested, entries) = coverage(vm, child, callback, true);
                live |= nested;
                count = count.saturating_add(entries);
            }
        }
    }
    (live, count)
}

pub(super) struct SelectedKernel(Value);

impl SelectedKernel {
    pub(super) fn call(self, rt: &mut Rt, args: &[Value]) -> PyResult<Value> {
        call::call(rt, self.0, args, Value::NONE)
    }
}

/// When a plain call from library bytecode has exactly the callback's builtin
/// receiver convention. Retain the native path for small scans, profilers, exotic
/// callables and any invocation that actually needs to bind a non-undefined `this`.
pub(super) fn direct_callback(rt: &Rt, callback: Value, this_arg: Value, count: usize) -> bool {
    // SAFETY: JS builtins always receive the active VM runtime.
    let vm = unsafe { crate::VmThread::from_rt_ref(rt) };
    vm.config().jit && eligible_callback(rt, callback, this_arg, count, 4 * usize::from(vm.config().jit_hotloop.max(1)))
}

/// Whether `callback` may run inside a library loop over `count` items: at least `minimum`
/// (a helper loop first interprets its prefix and records/compiles a native pass, which a
/// traversal barely over the hot threshold cannot amortize unless it is reused).
fn eligible_callback(rt: &Rt, callback: Value, this_arg: Value, count: usize, minimum: usize) -> bool {
    // SAFETY: js_runtime builtins always receive the active VM runtime.
    let vm = unsafe { crate::VmThread::from_rt_ref(rt) };
    if !this_arg.is_undefined() || count < minimum
        || vm.tracing_active() || rt.heap().alloc_observed()
    {
        return false;
    }
    let Some(function) = Gc::<Function>::exact(callback) else { return false };
    let code = function.code();
    // A large or looping body wants its own entry/loop traces. Nesting the
    // builtin driver around such calls replaces a cheap native traversal with
    // interpreted loop bookkeeping, but cannot inline the work.
    code.has_flags(CodeFlags::JS | CodeFlags::OPTIMIZED) && !code.is_resumable()
        && !code.jit_policy().contains(JitPolicy::NO_INLINE)
        && code.flags() & (CodeFlags::JS_ARGUMENTS | CodeFlags::JS_ARGC | CodeFlags::VARARGS | CodeFlags::VARKEYWORDS).bits() == 0
        && code.kwonly() == 0
        && code.frame_bound_for_callback()
        && (!code.has_flags(CodeFlags::METHOD) || code.has_flags(CodeFlags::JS_THIS))
}

/// A builtin-only leaf, retained by the runtime and passed to the loop as an
/// argument rather than obtained through a mutable JS global or prototype.
pub(super) fn kernel_native(rt: &mut Rt, key: &'static StateKey, def: &'static MethodDef) -> PyResult<Value> {
    let mut callable = state_rt(rt, key);
    if callable.is_unbound() {
        callable = descr::new_native_function(rt, def, Value::NONE)?;
        vm_of(rt).set_state(key, callable);
    }
    Ok(callable)
}

/// Calls the export `export` of `internal:es-builtins` with `args` (a method's receiver
/// first), loading the module on first use.
///
/// # Errors
/// Whatever the algorithm throws; module load failures.
pub(super) fn call(rt: &mut Rt, export: &'static str, args: &[Value]) -> PyResult<Value> {
    let mut module = state_rt(rt, &MODULE);
    if module.is_unbound() {
        module = library::load(vm_of(rt), "internal:es-builtins")?;
        vm_of(rt).set_state(&MODULE, module);
    }
    let key = name(rt, export)?;
    let function = attribute::getattr(rt, module, key)?;
    call::call(rt, function, args, Value::NONE)
}
