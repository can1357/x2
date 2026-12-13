//! Calls (codegen.md §1.5.6, §1.6, §1.7): the paths every call
//! takes, the one argument binder, generator creation and the call hook.
//!
//! # From bytecode
//!
//! The call handlers stage the callee in `R[B-2]` and the arguments from `R[B]` (F2), fetch
//! their X word, then hand the window to [`call_from_frame`] (`CALL`, `CALL_KW`),
//! [`call_method_from_frame`] (`CALL_METHOD`, F6) or [`call_ex_from_frame`] (`CALL_EX`):
//!
//! - an exact Python function called with exactly its positional arity pushes a `PY` frame
//!   inline ([`frame::enter_py`]) and continues at its `ENTER`;
//! - everything else goes through one slow path ([`call_slow`], [`call_ex_slow`]). For a
//!   Python function (or a `method` bound to one) it binds the arguments into the window and
//!   answers `MISSING`, and the handler pushes the frame: Python→Python calls never recurse
//!   on the native stack, whatever their arguments. A resumable function returns its new
//!   generator, coroutine or async generator. Any other callable (native functions, bound
//!   native methods, classes, objects with `__call__`) is called through
//!   `objects::call::call` and the result goes to `R[A]`.
//!
//! Exact, linked JS constructor bodies with a fixed positional signature also run in the
//! caller's driver. The continuation keeps the allocated receiver, using it unless the body
//! returns an object. Effectful prototype lookup and custom class allocation keep the native
//! constructor path.
//!
//! Once a site is warm its quickened forms (`crate::ops::calls`, caches.md "Call forms") push
//! these frames without this module: trailing defaults, a bound `method`'s or a callable
//! instance's receiver and cached keyword permutations included. Whatever their guards do not
//! prove comes back here through the canonical opcode, so the binder stays the only source of
//! argument errors.
//!
//! # From Rust
//!
//! [`call_value`] calls anything. `objects::call::call` hands exact Python functions to the
//! runtime's call hook, which is [`call_python`]: it pushes an `ENTRY` frame above the
//! innermost frame, binds, and runs a nested driver (F5). Neither side loops: this crate
//! never passes an exact function to `objects::call::call`, and that never runs one itself.
//! [`run_with_locals`] runs a function with no arguments and a locals mapping (module and
//! class bodies get it in their [`Code::locals_slot`]): `__build_class__`, `exec`, `eval`.
//!
//! # Binding (F7)
//!
//! The exact positional path needs nothing. Every other call goes to [`bind`], the only
//! implementation of Python's rules (CPython's `initialize_locals`, same messages): copy the
//! positional arguments, pack the excess into `*args`, match keywords (by identity, then by
//! string equality) against the parameters that are not positional-only, collect the rest in
//! `**kwargs`, then report too many positional arguments, fill positional defaults and
//! keyword-only defaults, and report what is missing. Messages name the function by its
//! `__qualname__`.
//!
//! A code object without the `OPTIMIZED` flag (a module or class body) called like a function
//! gets its globals in its locals slot ([`Code::locals_slot`]), as CPython's
//! `_PyFunction_Vectorcall` passes them. Module and class bodies run through
//! [`run_with_locals`] instead.

use core::fmt::Write;
use core::hint::cold_path;
use core::{ptr, slice};

use abi::{Ctl, FRAME_HEADER_SLOTS, FUNC_SLOT, Kind, RootRange, St, Thread, Value};
use compiler::CodeFlags;
use objects::descr::BoundMethod;
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::string::{self, Str};
use objects::tuple::{self, Tuple};
use objects::{
    BuiltinType, Exc, Gc, Name, PyResult, Raised, Rt, Slot, Type, attribute, call, container, mro,
    repr, to_abi,
};

use crate::code::Code;
use crate::frame::{self, Start, enter_py};
use crate::function::{self, Function, FunctionField, NO_FAST_ARITY};
use crate::generator::{self, AnyGen, GenKind};
use crate::operand::Operands;
use crate::scratch::rooted;
use crate::slow::{frame_overflow, recursion_error, slow, slow_opt};
use crate::state::VmThread;

/// Calls any callable with `args` (positionals, then one value per name in `kwnames`, a
/// tuple of str or `None`): the entry point for Rust code that must call Python.
pub fn call_value(
    vm: &mut VmThread,
    callable: Value,
    args: &[Value],
    kwnames: Value,
) -> PyResult<Value> {
    if callable.is_func() {
        return call_python(vm, callable, args, kwnames);
    }
    call::call(&mut vm.rt, callable, args, kwnames)
}

/// The call hook (objects-api §2.1): calls the exact Python function `callable`. A
/// resumable function returns its new generator object; any other runs in an `ENTRY` frame
/// and a nested driver.
pub fn call_python(
    vm: &mut VmThread,
    callable: Value,
    args: &[Value],
    kwnames: Value,
) -> PyResult<Value> {
    let Some(function) = Gc::<Function>::exact(callable) else {
        return call::call(&mut vm.rt, callable, args, kwnames);
    };
    // A Node-API function: its C callback without the wrapper's frame ([`enter_python`]).
    if kwnames.is_none()
        && function.code().has_flags(CodeFlags::VARARGS)
        && let Some(result) = crate::js_runtime::napi_api::direct_call(vm, function, None, args)
    {
        return result;
    }
    if function.entry().is_null() {
        let mut args_root = RootRange::new(args.as_ptr(), args.len());
        let mut names_root = RootRange::new(&raw const kwnames, 1);
        // SAFETY: both ranges and their immutable input storage are live until unlinked.
        unsafe {
            vm.rt.th.link_roots(&raw mut args_root);
            vm.rt.th.link_roots(&raw mut names_root);
        }
        let result = function::prepare(vm, function);
        // SAFETY: unlink the ranges in reverse linking order, including on error.
        unsafe {
            vm.rt.th.unlink_roots(&raw mut names_root);
            vm.rt.th.unlink_roots(&raw mut args_root);
        }
        result?;
    }
    if function.code().is_resumable() {
        // SAFETY: `args` is a live slice.
        return unsafe { make_generator(vm, function, None, args.as_ptr(), args.len(), kwnames) };
    }
    let base = frame::push_entry(vm, function, args)?;
    // A native's call is positional: a class member's receiver comes first (`positional_arity`).
    let arity = function.positional_arity();
    if !(kwnames.is_none() && arity != NO_FAST_ARITY && usize::from(arity) == args.len()) {
        // SAFETY: `base` is the frame `push_entry` just made innermost; its arguments are its
        // first slots and binding stays within its frame size.
        let bound = unsafe {
            bind(
                vm,
                function,
                None,
                base,
                args.len(),
                kwnames,
                Target::Frame(base),
            )
        };
        if let Err(raised) = bound {
            cold_path();
            // SAFETY: `base` is still the innermost frame.
            unsafe { frame::pop_entry(vm, base) };
            return Err(raised);
        }
    }
    // SAFETY: the frame is complete and bound; `entry` is its code's first instruction.
    let word = unsafe { frame::run_nested(vm, Start::At(function.entry()), base) };
    vm.rt.from_abi(word)
}

/// Calls an exact Python/JS function with an explicit receiver (`this`) bound to slot 0.
pub fn call_python_with_this(
    vm: &mut VmThread,
    function: Gc<Function>,
    this: Value,
    args: &[Value],
) -> PyResult<Value> {
    // A Node-API function: its C callback without the wrapper's frame ([`enter_python`]).
    if function.code().has_flags(CodeFlags::VARARGS)
        && let Some(result) = crate::js_runtime::napi_api::direct_call(vm, function, Some(this), args)
    {
        return result;
    }
    if function.entry().is_null() {
        let mut this_root = RootRange::new(&raw const this, 1);
        let mut args_root = RootRange::new(args.as_ptr(), args.len());
        // SAFETY: both ranges and their immutable input storage are live until unlinked.
        unsafe {
            vm.rt.th.link_roots(&raw mut this_root);
            vm.rt.th.link_roots(&raw mut args_root);
        }
        let result = function::prepare(vm, function);
        // SAFETY: unlink the ranges in reverse linking order, including on error.
        unsafe {
            vm.rt.th.unlink_roots(&raw mut args_root);
            vm.rt.th.unlink_roots(&raw mut this_root);
        }
        result?;
    }
    if function.code().is_resumable() {
        // SAFETY: `args` is a live slice.
        return unsafe {
            make_generator(
                vm,
                function,
                Some(this),
                args.as_ptr(),
                args.len(),
                Value::NONE,
            )
        };
    }
    let base = frame::push_entry(vm, function, &[])?;
    // SAFETY: the source is the full, live caller slice, even when it is longer
    // than the callee's frame. `bind` roots the inputs before it can allocate.
    let bound = unsafe {
        bind(
            vm,
            function,
            Some(this),
            args.as_ptr(),
            args.len(),
            Value::NONE,
            Target::Frame(base),
        )
    };
    if let Err(raised) = bound {
        // SAFETY: `base` is still the innermost frame.
        unsafe { frame::pop_entry(vm, base) };
        return Err(raised);
    }
    // SAFETY: the frame is complete and bound; `entry` is its code's first instruction.
    let word = unsafe { frame::run_nested(vm, Start::At(function.entry()), base) };
    vm.rt.from_abi(word)
}

/// Repeated calls of a rooted JavaScript callback with the same receiver.
/// Only plain, synchronous functions use the cached entry; everything else keeps the
/// ordinary `call_this` dispatch and argument binder.
pub(crate) struct RepeatedJsCall {
    callable: Value,
    this: Value,
    entry: Option<JsEntry>,
}

struct JsEntry {
    function: Gc<Function>,
    version: u32,
    nargs: usize,
    receiver: usize,
    copied: usize,
    params: usize,
    /// The count slot's value for `JS_ARGC` code, written after the parameters.
    argc: Option<Value>,
    frame: frame::EntryFrame,
}

impl RepeatedJsCall {
    pub(crate) const fn new(callable: Value, this: Value) -> Self {
        Self { callable, this, entry: None }
    }

    #[inline(always)]
    pub(crate) fn call(&mut self, rt: &mut Rt, args: &[Value]) -> PyResult<Value> {
        let vm = crate::js_runtime::vm_of(rt);
        if !vm.local.trace.active()
            && let Some(entry) = &self.entry
            && entry.nargs == args.len() && entry.version == entry.function.version() && entry.frame.matches(vm)
        {
            // SAFETY: this callback owns the (rooted) callee; its form and caller still match.
            return unsafe { entry.run(vm, self.this, args) };
        }
        self.prepare(vm, args)
    }

    #[cold]
    #[inline(never)]
    fn prepare(&mut self, vm: &mut VmThread, args: &[Value]) -> PyResult<Value> {
        if let Some(function) = Gc::<Function>::exact(self.callable)
            && !function.entry().is_null() && !vm.local.trace.active()
            && let Some(entry) = JsEntry::new(vm, function, function.version(), args.len())
        {
            let entry = self.entry.insert(entry);
            // SAFETY: validated this frame and argument layout immediately above.
            return unsafe { entry.run(vm, self.this, args) };
        }
        crate::js_runtime::call_this(&mut vm.rt, self.callable, self.this, args)
    }
}

impl JsEntry {
    fn new(vm: &VmThread, function: Gc<Function>, version: u32, nargs: usize) -> Option<Self> {
        let code = function.code();
        let complex = CodeFlags::VARARGS | CodeFlags::VARKEYWORDS | CodeFlags::JS_ARGUMENTS;
        if version == 0 || !code.has_flags(CodeFlags::JS | CodeFlags::OPTIMIZED)
            || code.flags() & complex.bits() != 0 || code.kwonly() != 0 || code.is_resumable()
        {
            return None;
        }
        let explicit_this = code.has_flags(CodeFlags::JS_THIS);
        let receiver = usize::from(explicit_this || code.has_flags(CodeFlags::METHOD));
        let params = code.argcount();
        // `JS_ARGC` code takes the count of explicit arguments in the slot after them.
        let argc = code.has_flags(CodeFlags::JS_ARGC).then(|| argc_value(nargs));
        if params < receiver {
            return None;
        }
        // Match the entry extent of call_python_with_this vs. a positional call.
        let frame_nargs = if explicit_this { 0 } else { nargs + receiver };
        // Without rest or `arguments`, JS binding drops every excess argument. Retain
        // the frame extent/nargs of an ordinary call, but do not write the dead values.
        let copied = nargs.min(params - receiver);
        let frame = frame::EntryFrame::new(vm, function, frame_nargs)?;
        Some(Self { function, version, nargs, receiver, copied, params, argc, frame })
    }

    /// # Safety
    /// The current caller, callee code and argument count match the prepared entry.
    #[inline(always)]
    unsafe fn run(&self, vm: &mut VmThread, this: Value, args: &[Value]) -> PyResult<Value> {
        // SAFETY: caller contract; nothing can collect before the bound values are written.
        let word = unsafe {
            let base = self.frame.activate(vm, self.function)?;
            if self.receiver != 0 {
                base.write(this);
            }
            frame::write_args(base.add(self.receiver), &args[..self.copied]);
            for slot in self.receiver + self.copied..self.params {
                base.add(slot).write(Value::UNDEFINED);
            }
            if let Some(argc) = self.argc {
                base.add(self.params).write(argc);
            }
            // Run ENTER and the ordinary return/unwind path on every invocation so locals,
            // cells, frame objects and recursion accounting are fresh.
            let entry = self.function.entry();
            let start = if vm.jit_engine_ptr().is_none() { Start::Interpreted(entry) } else { Start::At(entry) };
            frame::run_nested_inline(vm, start, base)
        };
        vm.rt.from_abi(word)
    }
}

/// Runs a function with a locals mapping.
///
/// CPython's `_PyEval_Vector(func, locals, no arguments)`, the entry of `__build_class__`
/// and of `exec`/`eval` of code objects: calls `function` with zero arguments through the
/// binder (so `lambda x: None` raises `<lambda>() missing 1 required positional argument:
/// 'x'`), and, for code without `OPTIMIZED` (module and class bodies), stores `locals` in
/// its [`Code::locals_slot`] as the body's locals mapping (codegen.md §1.7). An optimized
/// body ignores `locals`. A resumable function returns its new generator, coroutine or async
/// generator without running anything; for a top-level-await module (a coroutine without
/// `OPTIMIZED`) the image holds the coroutine in slot 0 and `locals` in slot 1, and awaiting
/// it runs the module (`eval` returns it, `exec` drops it). `JavaScript` resumable code gets
/// its JS view after the locals are stored ([`finish_generator`]): a top-level-await TS
/// module runs to its first `await` and gives its evaluation promise. Otherwise returns what the body
/// returns (`None`, or the `__class__` cell of a class body). Checks on the code object
/// (free variables for `exec`) are the caller's.
pub fn run_with_locals(
    vm: &mut VmThread,
    function: Gc<Function>,
    locals: Value,
) -> PyResult<Value> {
    if function.entry().is_null() {
        rooted(vm, 1, |vm, roots| {
            roots.set(0, locals);
            function::prepare(vm, function)
        })?;
    }
    let none: [Value; 0] = [];
    let code = function.code();
    if code.is_resumable() {
        // SAFETY: no arguments to read.
        let object = unsafe { bind_generator(vm, function, None, none.as_ptr(), 0, Value::NONE)? };
        if let Some(slot) = code.locals_slot() {
            object.set_slot(&vm.rt, slot, locals);
        }
        return finish_generator(vm, object);
    }
    let base = frame::push_entry(vm, function, &none)?;
    if !takes_exactly(function, 0) {
        // SAFETY: `base` is the frame `push_entry` just made innermost; binding stays within
        // its frame size.
        let bound = unsafe {
            bind(
                vm,
                function,
                None,
                base,
                0,
                Value::NONE,
                Target::Frame(base),
            )
        };
        if let Err(raised) = bound {
            cold_path();
            // SAFETY: `base` is still the innermost frame.
            unsafe { frame::pop_entry(vm, base) };
            return Err(raised);
        }
    }
    if let Some(slot) = code.locals_slot() {
        // SAFETY: a fixed slot of the frame just pushed.
        unsafe { base.add(slot).write(locals) };
    }
    // SAFETY: the frame is complete and bound; `entry` is its code's first instruction.
    let word = unsafe { frame::run_nested(vm, Start::At(function.entry()), base) };
    vm.rt.from_abi(word)
}

/// Calls from an instruction handler.
///
/// `CALL`/`CALL_KW` from a handler: calls `R[window-2]` with the `nargs` values from
/// `R[window]` (the last `len(kwnames)` named by `kwnames`, a tuple from the call site, or
/// `None`), result to `R[ret_dst]`. The handler has fetched its X word.
///
/// # Safety
/// Handler-body contract ([`crate::ops`]); the window is a verified call window.
#[inline(always)]
pub unsafe fn call_from_frame(
    st: &mut St,
    o: impl Operands,
    ret_dst: usize,
    window: usize,
    nargs: usize,
    kwnames: Value,
) -> Ctl {
    // SAFETY: the callee slot is part of the verified window.
    let callee = unsafe { st.r(window - 2) };
    if let Some(function) = Gc::<Function>::exact(callee)
        && kwnames.is_none()
        && takes_exactly(function, nargs)
    {
        // SAFETY: exact function, verified window (handler contract).
        return unsafe { enter_py(st, o, ret_dst, window, nargs, callee) };
    }
    if let Some(class) = Gc::<Type>::downcast(callee) {
        // SAFETY: the active runtime is immutably borrowed only for this native probe.
        let plan = objects::typeops::class_call_plan(unsafe { Rt::from_thread_ref(st.th) }, class);
        let init = match plan {
            objects::typeops::ClassCallPlan::PythonInit { init, .. } => Some(Some(init)),
            objects::typeops::ClassCallPlan::AllocateOnly { .. } => Some(None),
            objects::typeops::ClassCallPlan::Generic => None,
        };
        if let Some(init) = init {
            // SAFETY: the plan permits object.__new__, and the call window is verified.
            return unsafe {
                class_from_frame(st, o, ret_dst, window, nargs, kwnames, class, init)
            };
        }
    }
    let base = st.base.wrapping_add(window);
    let outcome = slow_opt!(st, o, call_slow(st.th, base, nargs, kwnames));
    // SAFETY: as above.
    unsafe { finish_call(st, o, ret_dst, window, outcome) }
}

/// Enters a fixed positional JS constructor after its pure class/prototype probe.
///
/// # Safety
/// Handler-body contract; B contains the constructor, B+1 the next `o.c() - 1` arguments.
/// The plan and arity are current, with an object-valued `proto` for a function constructor.
#[inline(always)]
pub(crate) unsafe fn js_new_from_frame(
    st: &mut St,
    o: impl Operands,
    plan: crate::js_runtime::JsNewPlan,
    arity: usize,
    proto: Value,
) -> Ctl {
    use crate::js_runtime::JsNewPlan;
    let window = o.b();
    let args = st.base.wrapping_add(window + 1);
    let target = st.base.wrapping_add(window + 2);
    let nargs = o.c() - 1;
    let (function, receiver) = plan.body();
    // SAFETY: this only reads the running stack's limit.
    if !unsafe { fits(VmThread::from_thread_ref(st.th), target, function.code().framesize()) } {
        let _ = slow!(st, o, recursion_error(st.th, Value::heap(Kind::Func, function.as_ptr())));
        return Ctl::Raise;
    }
    let instance = match plan {
        JsNewPlan::Class(class, _) => {
            let class = Value::heap(Kind::Obj, class.as_ptr());
            slow!(st, o, allocate_js_class(st.th, class, args, nargs))
        }
        JsNewPlan::Function(_) => slow!(st, o, allocate_js_receiver(st.th, proto)),
    };
    if function.code().has_flags(compiler::CodeFlags::JS_ARGUMENTS)
        || function.code().has_flags(compiler::CodeFlags::VARARGS)
    {
        // Class plans only. The ordinary binder roots the newly allocated receiver and
        // collects *all* explicit arguments (the `arguments` object, the rest array) before
        // overlapping the caller's window.
        let func = Value::heap(Kind::Func, function.as_ptr());
        let base = st.base.wrapping_add(window);
        let prepared = slow!(st, o, prepare_init(st.th, base, args, nargs, Value::NONE, func, instance));
        debug_assert!(prepared.is_missing());
        // SAFETY: prepare_init bound every parameter at B+2 and no allocation intervenes.
        return unsafe { frame::enter_cont_construct(st, o, o.a(), window, 0, func, instance, frame::CONT_JS_NEW) };
    }
    let skip = usize::from(receiver);
    let copy = nargs.min(arity - skip);
    // SAFETY: the complete frame fits; the source is still the rooted call window, and
    // neither binding nor publishing the continuation can allocate on the successful path.
    unsafe {
        ptr::copy(args, target.add(skip), copy);
        if receiver {
            target.write(instance);
        }
        for index in skip + copy..arity {
            target.add(index).write(Value::UNDEFINED);
        }
        if function.code().has_flags(compiler::CodeFlags::JS_ARGC) {
            target.add(arity).write(argc_value(nargs));
        }
        let func = Value::heap(Kind::Func, function.as_ptr());
        frame::enter_cont_construct(st, o, o.a(), window, 0, func, instance, frame::CONT_JS_NEW)
    }
}

/// The prototype was read from a rooted function's attribute table without callbacks.
#[cold]
#[inline(never)]
unsafe extern "C" fn allocate_js_receiver(th: *mut Thread, proto: Value) -> u64 {
    // SAFETY: the caller published the verified call window.
    let rt = unsafe { Rt::from_thread(th) };
    to_abi(crate::js_runtime::new_proto_dict_rt(rt, proto))
}

/// Calls a class whose native plan permits allocation followed by an optional Python init.
///
/// `init = None` is `AllocateOnly`; `Some` is the plan's exact Python function. The
/// ordinary binder writes `(instance, *args, **kwargs)` at `window + 2`, and `CONT_INIT`
/// retains the instance in the caller while that function runs in the current driver.
///
/// # Safety
/// Handler-body contract and a verified call window. `class` and `init` come from a
/// current `ClassCallPlan` or a class/metaclass-version-guarded cache.
#[inline(always)]
pub unsafe fn class_from_frame(
    st: &mut St,
    o: impl Operands,
    ret_dst: usize,
    window: usize,
    nargs: usize,
    kwnames: Value,
    class: Gc<Type>,
    init: Option<Value>,
) -> Ctl {
    let args = st.base.wrapping_add(window);
    // SAFETY: ordinary arguments occupy the verified, rooted call window.
    unsafe { class_from_inputs(st, o, ret_dst, window, args, nargs, kwnames, class, init) }
}

/// The class-entry path with either stack arguments or an explicitly rooted pack.
///
/// # Safety
/// As `class_from_frame`; args points at nargs rooted, stable values until preparation ends.
#[inline(always)]
unsafe fn class_from_inputs(
    st: &mut St,
    o: impl Operands,
    ret_dst: usize,
    window: usize,
    args: *const Value,
    nargs: usize,
    kwnames: Value,
    class: Gc<Type>,
    init: Option<Value>,
) -> Ctl {
    let class = Value::heap(Kind::Obj, class.as_ptr());
    let instance = slow!(st, o, allocate_class(st.th, class, args, nargs, kwnames));
    if let Some(init) = init {
        let target = st.base.wrapping_add(window + 2);
        // SAFETY: a PythonInit plan supplies an exact, class-owned Python function.
        let function = unsafe { crate::function::frame_function(init) };
        let arity = function.fast_arity();
        // Trailing defaults the exact path fills (`Variable()` for `__init__(self, v=0)`).
        let defaults = Gc::<Tuple>::downcast(function.defaults());
        let fill = usize::from(arity).wrapping_sub(nargs + 1);
        let exact = arity != NO_FAST_ARITY
            && usize::from(arity) > nargs
            && (fill == 0 || defaults.is_some_and(|defaults| tuple::len(defaults) >= fill));
        if kwnames.is_none() && exact {
            // The common constructor performs no second slow call, native allocation
            // or root-range registration: nothing here can collect before the push.
            // SAFETY: th belongs to the active VM; fits only reads its stack bound.
            let room = unsafe {
                fits(
                    VmThread::from_thread_ref(st.th),
                    target,
                    function.code().framesize(),
                )
            };
            if !room {
                let _ = slow!(st, o, recursion_error(st.th, init));
                return Ctl::Raise;
            }
            // SAFETY: the full callee frame fits; memmove permits the B-to-B+3 shift; the
            // defaults land in its parameter slots, below its frame size.
            unsafe {
                prepend_receiver(target, args, nargs, instance);
                if let Some(defaults) = defaults.filter(|_| fill != 0) {
                    let defaults = tuple::as_slice(&defaults);
                    target.add(nargs + 1).copy_from_nonoverlapping(
                        defaults.as_ptr().add(defaults.len() - fill),
                        fill,
                    );
                }
                return frame::enter_cont_init(st, o, ret_dst, window, 0, init, instance);
            }
        }
        let window_base = st.base.wrapping_add(window);
        let prepared = slow!(
            st,
            o,
            prepare_init(st.th, window_base, args, nargs, kwnames, init, instance)
        );
        if prepared.is_missing() {
            // SAFETY: preparation bound all arguments at B+2; no allocation occurs
            // before the complete CONT header and kept-instance slot are published.
            return unsafe { frame::enter_cont_init(st, o, ret_dst, window, 0, init, instance) };
        }
        // Resumable __init__ functions create an object, rather than entering a frame.
        // Their result has already passed through the same post-step as CONT_INIT.
    }
    // SAFETY: all inputs were read and every pre/post-step succeeded before this write.
    unsafe { st.w(ret_dst, instance) };
    Ctl::Next
}

/// Native allocation pre-step of the `ClassCallPlan`.
///
/// # Safety
/// th is published; class has an applicable plan and args is the rooted call window.
#[cold]
#[inline(never)]
unsafe extern "C" fn allocate_class(
    th: *mut Thread,
    class: Value,
    args: *const Value,
    nargs: usize,
    kwnames: Value,
) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { Rt::from_thread(th) };
    let class = Gc::<Type>::downcast(class).expect("class plan");
    // SAFETY: the verified window contains nargs rooted values.
    let args = unsafe { slice::from_raw_parts(args, nargs) };
    to_abi(objects::typeops::allocate_instance(
        rt, class, args, kwnames,
    ))
}

/// The receiver of a JS class plan: for a class extending `Error`, whose plan proved that
/// its exception allocator only allocates (`js_runtime::js_new_plan`, kept by the class
/// version), that allocator's instance directly; else [`allocate_class`]'s.
///
/// # Safety
/// As [`allocate_class`], for a current `JsNewPlan::Class` of `class`.
#[cold]
#[inline(never)]
unsafe extern "C" fn allocate_js_class(th: *mut Thread, class: Value, args: *const Value, nargs: usize) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { Rt::from_thread(th) };
    let class = Gc::<Type>::downcast(class).expect("class plan");
    // SAFETY: the verified window contains nargs rooted values.
    let args = unsafe { slice::from_raw_parts(args, nargs) };
    if class.layout().kind == Some(abi::ObjKind::Exception) {
        return to_abi(objects::exceptions::construct_allocating(rt, class, args));
    }
    to_abi(objects::typeops::allocate_instance(rt, class, args, Value::NONE))
}

/// Prepares init with the existing argument binder, without entering a nested driver.
///
/// # Safety
/// th is published, window contains nargs rooted inputs, init is an exact function,
/// and window+2 may be used for the new continuation's header/parameter area.
#[cold]
#[inline(never)]
unsafe extern "C" fn prepare_init(
    th: *mut Thread,
    window: *mut Value,
    args: *const Value,
    nargs: usize,
    kwnames: Value,
    init: Value,
    instance: Value,
) -> u64 {
    // SAFETY: caller contract.
    let vm = unsafe { VmThread::from_thread(th) };
    // Until the CONT header is published, B-4/B-3 are dead header slots to the
    // precise scanner. A fixed stack range avoids both that gap and a scratch Vec.
    let roots = [instance, init, kwnames];
    let mut range = RootRange::new(roots.as_ptr(), roots.len());
    // SAFETY: range and its fixed storage remain live until the unconditional unlink.
    unsafe { vm.rt.th.link_roots(&raw mut range) };
    // SAFETY: the original input window is rooted by the caller, and the three new
    // values are explicitly rooted even if binding invokes another Python driver.
    let result =
        unsafe { prepare_rooted_init(vm, window, args, nargs, roots[2], roots[1], roots[0]) };
    // SAFETY: linked above; both success and error paths pass through this unlink.
    unsafe { vm.rt.th.unlink_roots(&raw mut range) };
    to_abi(result)
}

/// Binds the already-rooted init inputs; MISSING means enter the prepared frame.
///
/// # Safety
/// As `prepare_init`, with init, instance and kwnames in a linked root range.
unsafe fn prepare_rooted_init(
    vm: &mut VmThread,
    window: *mut Value,
    args: *const Value,
    nargs: usize,
    kwnames: Value,
    init: Value,
    instance: Value,
) -> PyResult<Value> {
    let function = Gc::<Function>::exact(init).expect("Python init plan");
    let code = function.code();
    let target = window.wrapping_add(2);
    if !code.is_resumable()
        && (vm.rt.th.depth >= vm.rt.th.recursion_limit()
            || !fits(vm, target, code.framesize().max(nargs + 1)))
    {
        return Err(frame_overflow(&mut vm.rt, &code));
    }
    // SAFETY: enter_python copies inputs to roots before binding; target overlaps the
    // original window intentionally. Its exact path uses memmove for the +3 shift.
    let value =
        unsafe { enter_python(vm, function, Some(instance), target, args, nargs, kwnames)? };
    if value.is_missing() {
        return Ok(value);
    }
    objects::typeops::check_init_result(&mut vm.rt, value)?;
    Ok(Value::NONE)
}

/// `CALL_METHOD` from a handler (F6): after `LOAD_METHOD B-2, …`, `R[B]` is the receiver or
/// `NO_SELF` and `count` explicit arguments follow it. `kwnames` names their trailing values.
///
/// # Safety
/// As [`call_from_frame`].
#[inline(always)]
pub unsafe fn call_method_from_frame(
    st: &mut St,
    o: impl Operands,
    ret_dst: usize,
    b: usize,
    count: usize,
    kwnames: Value,
) -> Ctl {
    // SAFETY: verified window: `R[B-2]`, `R[B-1]` and `R[B]` are in the frame.
    unsafe {
        if st.r(b).is_no_self() {
            st.w(b - 1, st.r(b - 2));
            call_from_frame(st, o, ret_dst, b + 1, count, kwnames)
        } else if let Some(function) = Gc::<Function>::exact(st.r(b - 2))
            && function.code().has_flags(CodeFlags::JS_THIS)
        {
            js_this_method_from_frame(st, o, ret_dst, b, count, kwnames, function)
        } else {
            call_from_frame(st, o, ret_dst, b, count + 1, kwnames)
        }
    }
}

/// `CALL_METHOD` of a `JavaScript` function whose slot 0 is `this` (`CodeFlags::JS_THIS`)
/// with a real receiver in `R[B]`: the receiver becomes `this`.
///
/// `JS_THIS` code has no fast arity ([`function::NO_FAST_ARITY`]), because a plain `CALL`
/// must bind `undefined` as `this`; folding the receiver into the arguments as
/// [`call_from_frame`] does would make the binder treat it as the first argument. Its
/// receiver arity ([`Function::receiver_arity`]) admits the window as it stands. The
/// receiver rule that feeds this path (`JS_LOAD_METHOD`): `JS_THIS` and `METHOD` functions
/// and native prototype methods get the object as receiver; every other `JavaScript`
/// function stored on an object (arrow functions, functions not using `this`) gets
/// `NO_SELF`, so `obj.f(5)` passes `5` as the first argument.
///
/// # Safety
/// As [`call_method_from_frame`]; `R[B]` holds the receiver and `function` is `R[B-2]`.
#[inline(always)]
unsafe fn js_this_method_from_frame(
    st: &mut St,
    o: impl Operands,
    ret_dst: usize,
    b: usize,
    count: usize,
    kwnames: Value,
    function: Gc<Function>,
) -> Ctl {
    if kwnames.is_none() && takes_with_receiver(function, count + 1) {
        // The receiver and the arguments already sit in the parameter order.
        // SAFETY: linked exact function taking exactly the window's values (caller contract).
        return unsafe {
            enter_py(
                st,
                o,
                ret_dst,
                b,
                count + 1,
                Value::heap(Kind::Func, function.as_ptr()),
            )
        };
    }
    // An async method starts in this driver, the receiver its `this`.
    if kwnames.is_none()
        && ret_dst == o.a()
        && b == o.b()
        && b >= FRAME_HEADER_SLOTS
        && is_js_coroutine(&function.code())
    {
        if o.fast() {
            return Ctl::Exit(crate::slow::BAIL);
        }
        // SAFETY: the X word is fetched; the receiver and `count` values are in the window.
        if let Some(ctl) = unsafe {
            let receiver = st.r(b);
            start_js_coroutine(st, o, function, Some(receiver), b + 1, count)
        } {
            return ctl;
        }
    }
    let window = st.base.wrapping_add(b);
    let outcome = slow_opt!(st, o, js_this_method_slow(st.th, window, count, kwnames));
    // SAFETY: as for `call_from_frame`; on `MISSING` the window holds the bound frame.
    unsafe { finish_call(st, o, ret_dst, b, outcome) }
}

/// Slow path of [`js_this_method_from_frame`]: binds `window[0]` as `this` and the `nargs`
/// values after it as arguments (answering `MISSING`), or creates the generator.
///
/// # Safety
/// As [`call_slow`]; `window[-2]` is an exact `JS_THIS` function and `window[0]` its
/// receiver, followed by `nargs` values.
#[cold]
#[inline(never)]
unsafe extern "C" fn js_this_method_slow(
    th: *mut Thread,
    window: *mut Value,
    nargs: usize,
    kwnames: Value,
) -> u64 {
    // SAFETY: caller contract.
    let vm = unsafe { VmThread::from_thread(th) };
    // SAFETY: the callee and receiver slots are part of the window.
    let (callee, receiver) = unsafe { (window.offset(FUNC_SLOT).read(), window.read()) };
    let function = Gc::<Function>::exact(callee).expect("JS_THIS method callee");
    // SAFETY: caller contract; the binder copies the arguments to rooted scratch first.
    to_abi(unsafe {
        enter_python(
            vm,
            function,
            Some(receiver),
            window,
            window.add(1),
            nargs,
            kwnames,
        )
    })
}

/// `CALL_EX` from a handler: calls `R[window-2]` with `*R[window]` and `**R[window+1]`
/// (codegen.md §1.5.6; the compiler stages the packs as the window's two arguments).
///
/// # Safety
/// As [`call_from_frame`].
#[inline(always)]
pub unsafe fn call_ex_from_frame(
    st: &mut St,
    o: impl Operands,
    ret_dst: usize,
    window: usize,
) -> Ctl {
    // SAFETY: the callee slot belongs to the verified expanded-call window.
    let callee = unsafe { st.r(window - 2) };
    if Gc::<Type>::downcast(callee).is_some() {
        let base = st.base.wrapping_add(window);
        let packet = slow!(st, o, expanded_class_packet(st.th, base));
        // The original keyword-pack slot is live at CALL_EX, unlike its header slots.
        // Keep all expanded inputs there until the CONT header replaces it.
        // SAFETY: both original pack slots are part of the verified CALL_EX window.
        unsafe { st.w(window + 1, packet) };
        let packet = Gc::<Tuple>::exact(packet).expect("expanded class arguments");
        let count = tuple::len(packet) - 2;
        let callee = tuple::item(packet, count);
        let kwnames = tuple::item(packet, count + 1);
        let class = Gc::<Type>::downcast(callee).expect("expanded class callee");
        // Packing can run Python and change __new__, __init__ or the metaclass.
        // SAFETY: this immutable native probe cannot allocate or run Python.
        let plan = objects::typeops::class_call_plan(unsafe { Rt::from_thread_ref(st.th) }, class);
        let init = match plan {
            objects::typeops::ClassCallPlan::PythonInit { init, .. } => Some(Some(init)),
            objects::typeops::ClassCallPlan::AllocateOnly { .. } => Some(None),
            objects::typeops::ClassCallPlan::Generic => None,
        };
        let args = tuple::as_slice(&packet).as_ptr();
        if let Some(init) = init {
            // SAFETY: packet is rooted in B+1 and owns the immutable input span.
            return unsafe {
                class_from_inputs(st, o, ret_dst, window, args, count, kwnames, class, init)
            };
        }
        let value = slow!(
            st,
            o,
            expanded_generic_class(st.th, callee, args, count, kwnames)
        );
        // SAFETY: the result is written only after the full generic call succeeds.
        unsafe { st.w(ret_dst, value) };
        return Ctl::Next;
    }
    // `Context.run(step)` of an asyncio task step resumes the coroutine in this driver
    // (ADR 0121); the step's values stay rooted by the window's packs.
    // SAFETY: handler contract; `window` is the verified `CALL_EX` window.
    if let Some(step) = unsafe { generator::task_step_probe(st, window) } {
        let previous = slow!(st, o, generator::task_step_enter(st.th, &raw const step));
        // SAFETY: the probe found the frame to fit and the step is entered; the saved register
        // is one of the window's spare header words, not the result.
        return unsafe {
            st.w(generator::task_saved_slot(window, ret_dst), previous);
            generator::resume_for_task(st, o, step.object, ret_dst)
        };
    }
    // `Context.run(f, *args)` of an exact Python function runs `f` as a `CONT_CONTEXT` frame
    // of this driver (ADR 0121).
    // SAFETY: handler contract; `window` is the verified `CALL_EX` window.
    if let Some(ctl) = unsafe { context_run_from_frame(st, o, ret_dst, window) } {
        return ctl;
    }
    let base = st.base.wrapping_add(window);
    let outcome = slow_opt!(st, o, call_ex_slow(st.th, base));
    // SAFETY: as for `call_from_frame`.
    unsafe { finish_call(st, o, ret_dst, window, outcome) }
}

/// The most arguments after the callable a frameless `Context.run` passes.
const CONTEXT_RUN_ARGS: usize = 8;

/// `CALL_EX` of `Context.run(f, *args)` (window `window`, result to `ret_dst`) when the
/// context is not entered, `f` is an exact Python function taking exactly the positional
/// `args` (at most [`CONTEXT_RUN_ARGS`]) and there are no keywords: the context is entered and
/// `f` runs as a `CONT_CONTEXT` frame whose return or escaping exception exits the context
/// again (`frame::return_cont`, the unwinder). `None`, with nothing done, for any other call.
///
/// # Safety
/// Handler-body contract; `window` is the verified `CALL_EX` window.
unsafe fn context_run_from_frame(
    st: &mut St,
    o: impl Operands,
    ret_dst: usize,
    window: usize,
) -> Option<Ctl> {
    // SAFETY: `st.th` is the running thread; the borrow ends before the push.
    let vm = unsafe { VmThread::from_thread(st.th) };
    let hooks = vm.context_hooks()?;
    // SAFETY: the callee and both packs are slots of the verified window.
    let (callee, positional, keywords) =
        unsafe { (st.r(window - 2), st.r(window), st.r(window + 1)) };
    if !keywords.is_none() && Gc::<Dict>::exact(keywords).is_none_or(|kw| dict::len(kw) != 0) {
        return None;
    }
    let mut args = [Value::NONE; CONTEXT_RUN_ARGS + 1];
    let count = if let Some(items) = Gc::<List>::exact(positional) {
        let count = list::len(items);
        if count == 0 || count > args.len() {
            return None;
        }
        for (index, arg) in args.iter_mut().enumerate().take(count) {
            *arg = list::item_at(items, index)?;
        }
        count
    } else {
        let pack = Gc::<Tuple>::exact(positional)?;
        let items = tuple::as_slice(&pack);
        if items.is_empty() || items.len() > args.len() {
            return None;
        }
        args[..items.len()].copy_from_slice(items);
        items.len()
    };
    let function = Gc::<Function>::exact(args[0])
        .filter(|function| usize::from(function.positional_arity()) == count - 1)?;
    let context = (hooks.target)(vm, callee)?;
    if o.fast() && function.entry().is_null() {
        // Let the generic variant prepare the continuation, before entering the context.
        return Some(Ctl::Exit(crate::slow::BAIL));
    }
    let previous = (hooks.enter)(vm, context);
    // SAFETY: handler contract; `function` takes exactly the `count - 1` arguments.
    let ctl = unsafe {
        frame::enter_cont(
            st,
            o,
            function,
            &args[1..count],
            &[previous],
            frame::CONT_CONTEXT,
            ret_dst,
        )
    };
    if ctl == Ctl::Raise {
        // Preparation or the frame push failed: nothing will exit the context.
        // SAFETY: as above.
        let vm = unsafe { VmThread::from_thread(st.th) };
        (hooks.exit)(vm, previous);
    }
    Some(ctl)
}

/// Expands class-call packs exactly once, retaining inputs plus callee and keyword names.
///
/// # Safety
/// th is published and window is a verified `CALL_EX` pack window.
#[cold]
#[inline(never)]
unsafe extern "C" fn expanded_class_packet(th: *mut Thread, window: *const Value) -> u64 {
    // SAFETY: caller contract.
    let vm = unsafe { VmThread::from_thread(th) };
    // SAFETY: the callee and both packs are readable slots in the caller.
    let (callee, positional, keywords) = unsafe {
        (
            window.offset(FUNC_SLOT).read(),
            window.read(),
            window.add(1).read(),
        )
    };
    to_abi(with_expanded_inputs(
        vm,
        callee,
        positional,
        keywords,
        |vm, values| tuple::from_slice(&mut vm.rt, values),
    ))
}

/// Expands packs once into rooted `[arguments..., callee, keyword_names]` storage.
///
/// The temporary keyword keys share the same scratch allocation. Keeping the callee,
/// converted positional tuple, keyword dictionary and keyword-name tuple explicitly
/// rooted also covers native callbacks that perform an explicit collection.
fn with_expanded_inputs(
    vm: &mut VmThread,
    callee: Value,
    positional: Value,
    keywords: Value,
    body: impl FnOnce(&mut VmThread, &[Value]) -> PyResult<Value>,
) -> PyResult<Value> {
    rooted(vm, 3, |vm, roots| {
        roots.copy_from_slice(0, &[callee, positional, keywords]);
        roots.set(1, positional_tuple(vm, roots[1])?);
        let positional = Gc::<Tuple>::exact(roots[1]).expect("positional tuple");
        let keywords = Gc::<Dict>::exact(roots[2]);
        let npos = tuple::len(positional);
        let nkw = keywords.map_or(0, dict::len);
        let count = npos + nkw;
        rooted(vm, count + 2 + nkw, |vm, values| {
            values.set(count, roots[0]);
            for (index, slot) in values.cells()[..npos].iter().enumerate() {
                slot.set(tuple::item(positional, index));
            }
            if let Some(keywords) = keywords.filter(|_| nkw != 0) {
                check_keyword_keys(&mut vm.rt, roots[0], keywords)?;
                let mut cursor = 0;
                for index in 0..nkw {
                    let (key, value) =
                        dict::next_item(keywords, &mut cursor).expect("keyword item");
                    values.set(npos + index, value);
                    values.set(count + 2 + index, key);
                }
                values.set(
                    count + 1,
                    tuple::from_slice(&mut vm.rt, &values[count + 2..])?,
                );
            }
            body(vm, &values[..count + 2])
        })
    })
}

/// Runs a post-expansion Generic class plan without re-evaluating either pack.
///
/// # Safety
/// th is published; args and kwnames are kept by the packet in the caller's B+1 slot.
#[cold]
#[inline(never)]
unsafe extern "C" fn expanded_generic_class(
    th: *mut Thread,
    callee: Value,
    args: *const Value,
    nargs: usize,
    kwnames: Value,
) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { Rt::from_thread(th) };
    // SAFETY: the rooted packet owns nargs immutable inline values.
    let args = unsafe { slice::from_raw_parts(args, nargs) };
    to_abi(call::call(rt, callee, args, kwnames))
}

/// Completes a call after its slow path: push the bound frame (`None`), or store the result.
///
/// # Safety
/// As [`call_from_frame`]; `outcome` came from [`call_slow`] or [`call_ex_slow`] on this
/// window.
#[inline(always)]
unsafe fn finish_call(
    st: &mut St,
    o: impl Operands,
    ret_dst: usize,
    window: usize,
    outcome: Option<Value>,
) -> Ctl {
    // SAFETY: caller contract; on `None` the slow path left an exact function in the callee
    // slot and its bound parameters in the window.
    unsafe {
        match outcome {
            None => {
                let callee = st.r(window - 2);
                enter_py(st, o, ret_dst, window, 0, callee)
            }
            Some(result) => {
                st.w(ret_dst, result);
                Ctl::Next
            }
        }
    }
}

/// True when `function` takes exactly `nargs` positional arguments on the exact-arity path
/// (F7): nothing to bind.
#[inline(always)]
fn takes_exactly(function: Gc<Function>, nargs: usize) -> bool {
    let fast = function.fast_arity();
    fast != NO_FAST_ARITY && usize::from(fast) == nargs
}

/// True when `function` takes exactly `nargs` positional values, the receiver first, on the
/// exact-arity path ([`Function::receiver_arity`]): nothing to bind.
#[inline(always)]
fn takes_with_receiver(function: Gc<Function>, nargs: usize) -> bool {
    let arity = function.receiver_arity();
    arity != NO_FAST_ARITY && usize::from(arity) == nargs
}

/// True for `JavaScript` code that binds `undefined` as `this` whenever a call supplies no
/// receiver: `JS_THIS` without `METHOD` (a class member takes Python's first argument).
#[inline]
const fn takes_undefined_this(code: &Code) -> bool {
    code.has_flags(CodeFlags::JS_THIS) && !code.has_flags(CodeFlags::METHOD)
}

/// The receiver of a plain call of `function` from the running frame (no method receiver, no
/// bound `method`): `undefined` when `JavaScript` code calls a class method or accessor
/// (`METHOD | JS_THIS`) taken off its object (`const f = obj.m; f(x)`, a descriptor's `get`),
/// whose `this` that is; `None` otherwise, so Python code (`Base.m(self, x)`) passes the
/// receiver first.
fn plain_receiver(vm: &VmThread, function: Gc<Function>) -> Option<Value> {
    if !function.code().has_flags(CodeFlags::METHOD | CodeFlags::JS_THIS) {
        return None;
    }
    // SAFETY: the published caller (including the sentinel) has a header.
    let caller = unsafe { frame::header(vm.rt.th.base, FUNC_SLOT) };
    Gc::<Function>::exact(caller)
        .is_some_and(|caller| caller.code().has_flags(CodeFlags::JS))
        .then_some(Value::UNDEFINED)
}

/// The callee of a window, resolved for a Python-level call: an exact Python function, or
/// one inside an exact `method` object together with its receiver.
fn python_callee(rt: &Rt, callee: Value) -> Option<(Gc<Function>, Option<Value>)> {
    if let Some(function) = Gc::<Function>::exact(callee) {
        return Some((function, None));
    }
    let bound = Gc::<BoundMethod>::downcast(callee)?;
    if !rt.is_exact(callee, BuiltinType::Method) {
        return None;
    }
    Gc::<Function>::exact(bound.function()).map(|function| (function, Some(bound.receiver())))
}

/// Handles the slow path for calls.
///
/// Slow path of `CALL`, `CALL_KW` and `CALL_METHOD` for every call [`call_from_frame`] does
/// not push inline. `window` points at `R[B]`; the callee is at `window[-2]`. Returns
/// `MISSING` when it bound a Python function's arguments into the window (the callee slot
/// then holds that function and the handler pushes its frame), else the call's result.
///
/// # Safety
/// `th` is the running thread with `pc` and `base` published; `window` and its `nargs`
/// values lie in the running frame.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn call_slow(
    th: *mut Thread,
    window: *mut Value,
    nargs: usize,
    kwnames: Value,
) -> u64 {
    // SAFETY: caller contract.
    let vm = unsafe { VmThread::from_thread(th) };
    // SAFETY: the callee slot is part of the window.
    let callee = unsafe { window.offset(FUNC_SLOT).read() };
    let Some((function, receiver)) = python_callee(&vm.rt, callee) else {
        if crate::js_runtime::call_errors::js_call_of_non_callable(vm, callee) {
            cold_path();
            return to_abi(Err(crate::js_runtime::call_errors::not_a_function(vm, callee)));
        }
        // SAFETY: the published frame roots the call window; the names are a code constant.
        return to_abi(unsafe {
            let args = slice::from_raw_parts(window, nargs);
            call::call_from_frame(&mut vm.rt, callee, args, kwnames)
        });
    };
    let receiver = receiver.or_else(|| plain_receiver(vm, function));
    // SAFETY: caller contract; the arguments are the window's own values.
    to_abi(unsafe { enter_python(vm, function, receiver, window, window, nargs, kwnames) })
}

/// Binds a Python function's call into `window` (answering `MISSING`), or creates its
/// generator. The arguments are the `nargs` values at `args`, after `receiver` (a bound
/// `method`) when there is one.
///
/// # Safety
/// `window` is a call window of the running frame (`window[-2]` is the callee slot); `args`
/// is `window` itself or rooted scratch slots holding `nargs` values.
unsafe fn enter_python(
    vm: &mut VmThread,
    function: Gc<Function>,
    receiver: Option<Value>,
    window: *mut Value,
    args: *const Value,
    nargs: usize,
    kwnames: Value,
) -> PyResult<Value> {
    // A Node-API function: its wrapper (a rest-parameter function) only passes the call on
    // to the C callback, which runs here without the wrapper's frame and arguments array.
    if kwnames.is_none()
        && function.code().has_flags(CodeFlags::VARARGS)
        // SAFETY: caller contract: `nargs` readable values, rooted by the caller.
        && let Some(result) = crate::js_runtime::napi_api::direct_call(vm, function, receiver, unsafe {
            slice::from_raw_parts(args, nargs)
        })
    {
        return result;
    }
    function::prepare(vm, function)?;
    if function.code().is_resumable() {
        // SAFETY: caller contract.
        return unsafe { make_generator(vm, function, receiver, args, nargs, kwnames) };
    }
    if let Some(receiver) = receiver
        && kwnames.is_none()
        && takes_with_receiver(function, nargs + 1)
    {
        if !fits(vm, window, nargs + 1) {
            return Err(frame_overflow(&mut vm.rt, &function.code()));
        }
        // SAFETY: the shifted arguments fit the stack (checked above), and nothing allocates
        // before the handler pushes the frame.
        unsafe {
            prepend_receiver(window, args, nargs, receiver);
        }
    } else {
        // SAFETY: caller contract.
        unsafe {
            bind(
                vm,
                function,
                receiver,
                args,
                nargs,
                kwnames,
                Target::Frame(window),
            )?;
        };
    }
    // SAFETY: the callee slot is part of the window.
    unsafe {
        window
            .offset(FUNC_SLOT)
            .write(Value::heap(Kind::Func, function.as_ptr()));
    };
    Ok(Value::MISSING)
}

/// Stages receiver followed by the inputs, permitting overlapping call windows.
///
/// # Safety
/// args has nargs readable values; target has nargs+1 writable slots. Nothing may
/// collect before the caller publishes the prepared frame.
#[inline(always)]
const unsafe fn prepend_receiver(
    target: *mut Value,
    args: *const Value,
    nargs: usize,
    receiver: Value,
) {
    // SAFETY: caller contract; memmove is required for the overlapping +1/+3 shifts.
    unsafe {
        ptr::copy(args, target.add(1), nargs);
        target.write(receiver);
    }
}

/// Handles the slow path for `CALL_EX`.
///
/// Slow path of `CALL_EX`: unpacks `*window[0]` (a tuple, a list, or any iterable) and
/// `**window[1]` (`None` or an exact dict of str keys), then calls like [`call_slow`]:
/// `MISSING` when a Python function's frame is bound in the window, else the result.
///
/// # Safety
/// As [`call_slow`], with the two packs at `window[0]` and `window[1]`.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn call_ex_slow(th: *mut Thread, window: *mut Value) -> u64 {
    // SAFETY: caller contract.
    let vm = unsafe { VmThread::from_thread(th) };
    // SAFETY: the callee and the packs are slots of the window.
    let (callee, positional, keywords) = unsafe {
        (
            window.offset(FUNC_SLOT).read(),
            window.read(),
            window.add(1).read(),
        )
    };
    // SAFETY: caller contract.
    to_abi(unsafe { call_ex(vm, window, callee, positional, keywords) })
}

/// [`call_ex_slow`] in the `objects` error model.
///
/// # Safety
/// As [`call_ex_slow`].
unsafe fn call_ex(
    vm: &mut VmThread,
    window: *mut Value,
    callee: Value,
    positional: Value,
    keywords: Value,
) -> PyResult<Value> {
    with_expanded_inputs(vm, callee, positional, keywords, |vm, values| {
        let count = values.len() - 2;
        let callee = values[count];
        let kwnames = values[count + 1];
        let values = &values[..count];
        match python_callee(&vm.rt, callee) {
            // SAFETY: the values are rooted scratch slots, copied by the binder before it
            // writes the window (caller contract for the window).
            Some((function, receiver)) => unsafe {
                let receiver = receiver.or_else(|| plain_receiver(vm, function));
                enter_python(
                    vm,
                    function,
                    receiver,
                    window,
                    values.as_ptr(),
                    values.len(),
                    kwnames,
                )
            },
            None if crate::js_runtime::call_errors::js_call_of_non_callable(vm, callee) => {
                cold_path();
                Err(crate::js_runtime::call_errors::not_a_function(vm, callee))
            }
            // SAFETY: the bytecode call site is published; with_expanded_inputs registered
            // precise roots for the callee, values and names until this closure returns.
            None => unsafe { call::call_from_frame(&mut vm.rt, callee, values, kwnames) },
        }
    })
}

/// Rejects a `**` pack with a key that is not a str.
///
/// CPython does this when it unpacks the dict for the call (`_PyStack_UnpackDict`), with the
/// unprefixed `TypeError: keywords must be strings`, whatever the callee. The exception is a
/// class whose `__new__` and `__init__` are both `object`'s: CPython hands it the dict
/// unconverted, so `object`'s own argument check (`C() takes no arguments`) reports first.
fn check_keyword_keys(rt: &mut Rt, callee: Value, keywords: Gc<Dict>) -> PyResult<()> {
    let mut cursor = 0;
    let mut all_str = true;
    while let Some((key, _)) = dict::next_item(keywords, &mut cursor) {
        if Gc::<Str>::downcast(key).is_none() {
            all_str = false;
            break;
        }
    }
    if all_str || takes_no_arguments(rt, callee) {
        return Ok(());
    }
    Err(rt.raise(Exc::TypeError, "keywords must be strings"))
}

/// True when `callee` is a class whose `__new__` and `__init__` are `object`'s.
fn takes_no_arguments(rt: &Rt, callee: Value) -> bool {
    let Some(class) = Gc::<Type>::downcast(callee) else {
        return false;
    };
    let object = rt.ty(BuiltinType::Object);
    [Name::New, Name::Init]
        .into_iter()
        .all(|name| mro::lookup_name(rt, class, name) == mro::lookup_name(rt, object, name))
}

/// `CALL_EX`'s positional pack as a tuple: a tuple as is, a list or any other iterable
/// through `tuple()`; `TypeError: Value after * must be an iterable, not T` (CPython 3.15).
fn positional_tuple(vm: &mut VmThread, pack: Value) -> PyResult<Value> {
    if pack.is_tuple() {
        return Ok(pack);
    }
    let rt = &mut vm.rt;
    let ty = rt.type_of(pack);
    if !pack.is_list() && ty.slot(Slot::Iter).is_none() && !container::sequence_item(ty) {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "Value after * must be an iterable, not {}",
                rt.type_name(pack)
            ),
        ));
    }
    let tuple_type = rt.ty(BuiltinType::Tuple).value(rt);
    call::call(rt, tuple_type, &[pack], Value::NONE)
}

/// CPython's `_PyObject_FunctionStr`, used in call-error messages: `module.qualname()`, or
/// `qualname()` for builtins and objects without a str `__module__`, or `str(callee)` when it
/// has no `__qualname__`.
pub fn function_str(rt: &mut Rt, callee: Value) -> PyResult<String> {
    let qualname_key = rt.name(Name::QualName);
    let Some(qualname) = attribute::getattr_opt(rt, callee, qualname_key)? else {
        let text = repr::to_str(rt, callee)?;
        return Ok(text_of(text));
    };
    let qualname = text_of(repr::to_str(rt, qualname)?);
    let module_key = rt.name(Name::Module);
    let module = attribute::getattr_opt(rt, callee, module_key)?;
    let module = module.and_then(|module| Gc::<Str>::downcast(module).map(|text| text.to_string()));
    Ok(match module {
        Some(module) if module != "builtins" => format!("{module}.{qualname}()"),
        _ => format!("{qualname}()"),
    })
}

/// The text of a str value (`?` for anything else).
fn text_of(value: Value) -> String {
    Gc::<Str>::downcast(value).map_or_else(|| "?".to_owned(), |text| text.to_string())
}

/// True when `slots` values from `at` (plus the next frame's header) fit the value stack.
fn fits(vm: &VmThread, at: *mut Value, slots: usize) -> bool {
    let room = vm.rt.th.stack_end.addr().saturating_sub(at.addr()) / size_of::<Value>();
    slots + FRAME_HEADER_SLOTS <= room
}

/// Where [`bind`] writes the bound parameters.
#[derive(Clone, Copy)]
enum Target {
    /// A frame (or call window) at this `BASE`: written raw (stack slots need no barrier).
    Frame(*mut Value),
    /// A generator's slot image.
    Image(AnyGen),
}

/// What a call of a resumable function returns: [`bind_generator`]'s object, given to
/// [`finish_generator`].
///
/// # Safety
/// `args` points at `nargs` readable values that stay alive for the call.
unsafe fn make_generator(
    vm: &mut VmThread,
    function: Gc<Function>,
    receiver: Option<Value>,
    args: *const Value,
    nargs: usize,
    kwnames: Value,
) -> PyResult<Value> {
    // SAFETY: caller contract.
    let object = unsafe { bind_generator(vm, function, receiver, args, nargs, kwnames)? };
    finish_generator(vm, object)
}

/// What a call of resumable code returns once `object` is bound: the object itself for
/// Python code, so no instruction runs (codegen.md §1.6); for `JavaScript` code its JS view
/// (`js_runtime::asyncfn`): an async function runs to its first `await` and gives its
/// promise, an async generator gives its wrapper.
#[inline]
fn finish_generator(vm: &mut VmThread, object: AnyGen) -> PyResult<Value> {
    if object.func().code().has_flags(CodeFlags::JS) {
        return crate::js_runtime::asyncfn::finish_js_resumable(vm, object);
    }
    Ok(object.value())
}

/// Creates the generator, coroutine or async generator for a call of a resumable function:
/// binds the arguments into its image (slot 0 = the object) and returns it. No instruction
/// runs.
///
/// # Safety
/// `args` points at `nargs` readable values that stay alive for the call.
unsafe fn bind_generator(
    vm: &mut VmThread,
    function: Gc<Function>,
    receiver: Option<Value>,
    args: *const Value,
    nargs: usize,
    kwnames: Value,
) -> PyResult<AnyGen> {
    let code = function.code();
    let kind = GenKind::of(&code).expect("resumable code has a generator kind");
    let object = generator::alloc(&mut vm.rt, kind, function)?;
    let receiver = if takes_undefined_this(&code) {
        Some(receiver.unwrap_or(Value::UNDEFINED))
    } else {
        receiver
    };
    let arity = if code.has_flags(CodeFlags::JS) {
        code.argcount()
    } else {
        nargs + usize::from(receiver.is_some())
    };
    if kwnames.is_none() && takes_positionally(&code, arity) {
        // No names, rest or arguments object. Python needs an exact positional
        // match; JS pads or drops arguments. Neither needs scratch roots.
        // SAFETY: the caller keeps the argument window live until the binding finishes.
        let args = if nargs == 0 { &[] } else { unsafe { slice::from_raw_parts(args, nargs) } };
        object.bind_args(&vm.rt, code.param_base(), code.argcount(), receiver, args);
    } else {
        // SAFETY: caller contract.
        unsafe {
            bind(
                vm,
                function,
                receiver,
                args,
                nargs,
                kwnames,
                Target::Image(object),
            )?;
        };
    }
    if let Some(slot) = code.locals_slot() {
        // Non-`OPTIMIZED` code called like a function: its globals are its locals.
        object.set_slot(&vm.rt, slot, function.globals());
    }
    object.set_slot(&vm.rt, 0, object.value());
    Ok(object)
}

/// How a trace binds the in-driver start of the JS async function `function`
/// ([`start_js_coroutine`]'s frame binding): `Some(implicit_this)` when the receiver (or
/// `undefined`, with `implicit_this`, for `this`-reading code called without one) and the
/// positional arguments go straight into the frame, missing ones `undefined`; `None` for a
/// function that is not linked, not a JS coroutine's, or needs the binder.
pub fn eager_frame_binding(function: Gc<Function>) -> Option<bool> {
    let code = function.code();
    (!function.entry().is_null()
        && is_js_coroutine(&code)
        && takes_positionally(&code, code.argcount())
        && code.locals_slot().is_none())
    .then(|| takes_undefined_this(&code))
}

/// Whether `code` is a JS async function's: its call starts a coroutine and gives a promise.
#[inline]
pub(crate) fn is_js_coroutine(code: &Code) -> bool {
    code.has_flags(CodeFlags::JS) && GenKind::of(code) == Some(GenKind::Coroutine)
}

/// Eagerly enter a JS coroutine in the current bytecode driver. Its private promise
/// is first needed on suspension or delivery to the caller, not during its body.
/// `receiver` and the `nargs` values at `R[first..]` bind as a native call's would
/// ([`bind_generator`]). `None` before any effect while a tool or a recording must see the
/// ordinary call.
///
/// # Safety
/// This is a generic call with X fetched whose window B (at least a frame header above the
/// base) holds `nargs` values at `first`; `function` is a JS coroutine function.
pub(crate) unsafe fn start_js_coroutine(
    st: &mut St, o: impl Operands, function: Gc<Function>,
    receiver: Option<Value>, first: usize, nargs: usize,
) -> Option<Ctl> {
    let vm = unsafe { VmThread::from_thread(st.th) };
    // A JIT recording follows the frame (`jit::record::Recorder::push_eager_frame`) or has
    // ended before this call; the `--record` text recorder sees the ordinary call.
    if vm.tracing_active()
        || vm.rt.heap().alloc_observed()
        || (vm.recording() && vm.interpreter().hot.recording())
    {
        return None;
    }
    unsafe { crate::slow::publish(st, o) };
    let args = st.base.wrapping_add(first);
    if function::prepare(vm, function).is_err() {
        return Some(Ctl::Raise);
    }
    let code = function.code();
    // Positional parameters go from the call window straight into the frame: the image of
    // a running object is not read, and the first suspension copies the live frame into it.
    let direct = takes_positionally(&code, code.argcount()) && code.locals_slot().is_none();
    let object = if direct {
        let kind = GenKind::of(&code).expect("resumable code has a generator kind");
        generator::alloc(&mut vm.rt, kind, function)
    } else {
        // SAFETY: caller contract: the window holds `nargs` values at `args`.
        unsafe { bind_generator(vm, function, receiver, args, nargs, Value::NONE) }
    };
    let Ok(object) = object else {
        return Some(Ctl::Raise);
    };
    let receiver = if takes_undefined_this(&code) {
        Some(receiver.unwrap_or(Value::UNDEFINED))
    } else {
        receiver
    };
    let pushed = unsafe { generator::resume_for_js_call(st, o, object, Value::NONE, object.value(), o.b()) };
    if direct {
        let (count, offset) = (code.argcount(), usize::from(receiver.is_some()));
        if pushed {
            // As `AnyGen::bind_args`: the receiver first, missing arguments `undefined`.
            // SAFETY: `st.base` is the pushed frame, above the caller's window; nothing
            // allocates between the push and these writes.
            unsafe {
                st.base.write(object.value());
                if count != 0 {
                    let dest = st.base.add(code.param_base());
                    if let Some(this) = receiver {
                        dest.write(this);
                    }
                    let copied = nargs.min(count - offset);
                    ptr::copy_nonoverlapping(args, dest.add(offset), copied);
                    for index in offset + copied..count {
                        dest.add(index).write(Value::UNDEFINED);
                    }
                }
            }
        } else {
            // The native entry below starts the object from its image.
            let vm = unsafe { VmThread::from_thread(st.th) };
            // SAFETY: caller contract: the window holds `nargs` values at `args`.
            let args = if nargs == 0 { &[] } else { unsafe { slice::from_raw_parts(args, nargs) } };
            object.bind_args(&vm.rt, code.param_base(), count, receiver, args);
            object.set_slot(&vm.rt, 0, object.value());
        }
    }
    if pushed {
        return Some(Ctl::Next);
    }
    // Stack pressure: use the ordinary checked native entry (and its rejection
    // semantics), without rebinding the already-created coroutine.
    let vm = unsafe { VmThread::from_thread(st.th) };
    Some(match finish_generator(vm, object) {
        Ok(promise) => { unsafe { st.w(o.a(), promise) }; Ctl::Next }
        Err(_) => Ctl::Raise,
    })
}

/// Creates the generator of an exact resumable function from a quickened call.
///
/// `callee` (a generator, coroutine or async generator function) is called with the `nargs`
/// plain positional values at `args` (`CALL_PY_EXACT`'s generator plan;
/// [`takes_positionally`] holds).
///
/// # Safety
/// `th` is published by `slow!`; `args` points at `nargs` rooted values of the call window.
#[cold]
#[inline(never)]
pub unsafe fn generator_from_window(
    th: *mut Thread,
    callee: Value,
    args: *const Value,
    nargs: usize,
) -> u64 {
    // SAFETY: caller contract.
    let vm = unsafe { VmThread::from_thread(th) };
    let Some(function) = Gc::<Function>::exact(callee) else {
        return to_abi(Err(vm
            .rt
            .raise(Exc::SystemError, "generator call plan without a function")));
    };
    if let Err(error) = function::prepare(vm, function) {
        return to_abi(Err(error));
    }
    // SAFETY: caller contract.
    to_abi(unsafe { make_generator(vm, function, None, args, nargs, Value::NONE) })
}

/// True when `code` takes exactly `given` plain positional parameters (no keyword-only,
/// `*args` or `**kwargs`), so a positional call binds them in order with no defaults and no
/// error: what the exact-arity path accepts, for resumable code too.
pub(crate) const fn takes_positionally(code: &Code, given: usize) -> bool {
    code.argcount() == given
        && code.kwonly() == 0
        && !code.has_flags(CodeFlags::VARARGS)
        && !code.has_flags(CodeFlags::VARKEYWORDS)
        && !code.has_flags(CodeFlags::JS_ARGUMENTS)
        && !code.has_flags(CodeFlags::JS_ARGC)
}

/// The value of the count slot of `CodeFlags::JS_ARGC` code for `count` explicit arguments.
#[inline(always)]
pub fn argc_value(count: usize) -> Value {
    Value::int(count as i64).expect("an argument count fits an immediate int")
}

/// Whether `code` is `JavaScript` code whose only binding work beyond copying positional
/// arguments and filling `undefined` is its `JS_ARGC` count slot, right after the formal
/// parameters: what [`bind`]'s and the call fast paths' argument-count binding covers.
pub const fn binds_argc_only(code: &Code) -> bool {
    code.has_flags(CodeFlags::JS)
        && code.has_flags(CodeFlags::JS_ARGC)
        && code.kwonly() == 0
        && code.param_base() == 0
        && !code.has_flags(CodeFlags::VARARGS)
        && !code.has_flags(CodeFlags::VARKEYWORDS)
        && !code.is_resumable()
}

/// Binds `receiver` (if any) followed by the `nargs` values at `args` (positionals, then the
/// keyword values named by `kwnames`) to `function`'s parameters and writes them to `target`
/// from slot `param_base`. The values are copied to rooted scratch slots first, so `args`
/// may overlap the target.
///
/// # Safety
/// `args` points at `nargs` readable values; a frame target has room for `param_base +
/// param_count` slots below the stack end (checked) and is rooted (the innermost frame, or
/// a window of it).
unsafe fn bind(
    vm: &mut VmThread,
    function: Gc<Function>,
    receiver: Option<Value>,
    args: *const Value,
    nargs: usize,
    kwnames: Value,
    target: Target,
) -> PyResult<()> {
    let code = function.code();
    let base = code.param_base();
    let count = code.param_count();
    // `JavaScript` `this` (slot 0 of `JS_THIS` code): the receiver of a method call, else
    // `undefined` for a plain call. A class member's callers chose ([`plain_receiver`]).
    let receiver = if takes_undefined_this(&code) {
        Some(receiver.unwrap_or(Value::UNDEFINED))
    } else {
        receiver
    };
    let given = nargs + usize::from(receiver.is_some());
    if let Target::Frame(frame) = target {
        if !fits(vm, frame, base + count) {
            return Err(frame_overflow(&mut vm.rt, &code));
        }
        // A simple JS signature needs no temporary roots: positional values go
        // straight to slot zero, excess arguments are ignored, and defaults
        // consume `undefined` in the bytecode prologue. The receiver-arity guard
        // excludes rest, `arguments`, keyword-only and hidden leading slots.
        // `JS_ARGC` code binds the same way, then stores the count of explicit arguments
        // (the receiver excluded) after the formal parameters.
        if kwnames.is_none() && binds_argc_only(&code) {
            let params = count - 1;
            let this = usize::from(code.has_flags(CodeFlags::JS_THIS) || code.has_flags(CodeFlags::METHOD));
            // SAFETY: as for the simple signature below; the count is an immediate.
            unsafe {
                let supplied = if let Some(this_value) = receiver {
                    let copied = nargs.min(params.saturating_sub(1));
                    if params != 0 {
                        prepend_receiver(frame, args, copied, this_value);
                    }
                    copied + usize::from(params != 0)
                } else {
                    let copied = nargs.min(params);
                    if !ptr::eq(frame, args) {
                        ptr::copy(args, frame, copied);
                    }
                    copied
                };
                slice::from_raw_parts_mut(frame.add(supplied), params - supplied).fill(Value::UNDEFINED);
                frame.add(params).write(argc_value(given.saturating_sub(this)));
            }
            return Ok(());
        }
        if kwnames.is_none() && code.has_flags(CodeFlags::JS) && function.receiver_arity() != NO_FAST_ARITY {
            if count != 0 {
                // SAFETY: the entire target window fits and `args` has `nargs`
                // readable values. Copy first in case source and target overlap;
                // no call or allocation can observe a partially bound frame.
                unsafe {
                    let supplied = if let Some(this) = receiver {
                        let copied = nargs.min(count - 1);
                        prepend_receiver(frame, args, copied, this);
                        copied + 1
                    } else {
                        let copied = nargs.min(count);
                        if !ptr::eq(frame, args) {
                            ptr::copy(args, frame, copied);
                        }
                        copied
                    };
                    slice::from_raw_parts_mut(frame.add(supplied), count - supplied).fill(Value::UNDEFINED);
                }
            }
            return Ok(());
        }
        // SAFETY: the target window fits (above); caller contract for `args`.
        if kwnames.is_none() && unsafe { bind_js_rest(&mut vm.rt, &code, receiver, args, nargs, frame.add(base))? } {
            if let Some(slot) = code.locals_slot() {
                // SAFETY: room checked above; stack slots never need a barrier.
                unsafe { frame.add(slot).write(function.globals()) };
            }
            return Ok(());
        }
        // SAFETY: the target window fits (above); caller contract for `args`.
        if !code.has_flags(CodeFlags::JS)
            && unsafe { bind_defaults(&mut vm.rt, function, &code, receiver, args, nargs, kwnames, frame.add(base))? }
        {
            if let Some(slot) = code.locals_slot() {
                // SAFETY: room checked above; stack slots never need a barrier.
                unsafe { frame.add(slot).write(function.globals()) };
            }
            return Ok(());
        }
    }
    rooted(&mut vm.rt, given + count, |rt: &mut Rt, slots| {
        let (mut inputs, mut params) = slots.split_at_mut(given);
        let next = if let Some(receiver) = receiver {
            inputs.set(0, receiver);
            1
        } else {
            0
        };
        // SAFETY: caller contract: `nargs` readable values.
        inputs.copy_from_slice(next, unsafe { slice::from_raw_parts(args, nargs) });
        params.fill(Value::UNBOUND);
        bind_params(rt, function, &code, &inputs, kwnames, &mut params)?;
        match target {
            Target::Frame(frame) => {
                // SAFETY: room checked above; stack slots never need a barrier.
                unsafe {
                    if let Some(slot) = code.locals_slot() {
                        frame.add(slot).write(function.globals());
                    }
                    ptr::copy_nonoverlapping(params.as_ptr(), frame.add(base), count);
                }
            }
            Target::Image(object) => write_image(rt, object, base, &params),
        }
        Ok(())
    })
}

/// Runs `allocate` with the receiver `this` and the `nargs` values at `args` linked as roots,
/// for a binder that allocates while its inputs may lie in unrooted native storage.
///
/// # Safety
/// `args` is readable for `nargs` values, unchanged while `allocate` runs.
unsafe fn with_rooted<R>(rt: &mut Rt, this: Value, args: *const Value, nargs: usize, allocate: impl FnOnce(&mut Rt) -> R) -> R {
    let mut this_root = RootRange::new(&raw const this, 1);
    let mut args_root = RootRange::new(args, nargs);
    // SAFETY: both ranges and their storage outlive the links; unlinked in reverse order.
    unsafe {
        rt.th.link_roots(&raw mut this_root);
        rt.th.link_roots(&raw mut args_root);
    }
    let result = allocate(rt);
    // SAFETY: linked above.
    unsafe {
        rt.th.unlink_roots(&raw mut args_root);
        rt.th.unlink_roots(&raw mut this_root);
    }
    result
}

/// [`bind`] of a positional JS call of a function with a rest parameter (`function
/// (a, ...rest)`) straight into the frame's parameter slots `params`, without the general
/// binder's scratch copy: the receiver and leading arguments go to their parameters (missing
/// ones `undefined`), the others into a new array for the rest parameter. `false`, with the
/// arguments untouched, for any other signature (`arguments`, keyword-only parameters) or a
/// receiver that no parameter takes; the general binder then decides.
///
/// The only allocation is the array, before any argument moves, with the inputs linked as
/// roots ([`with_rooted`]); it runs no JS and the heap does not move objects.
///
/// # Safety
/// `params` has room for the code's parameters; `args` holds `nargs` readable values, which
/// may overlap `params`.
#[inline(never)]
unsafe fn bind_js_rest(
    rt: &mut Rt,
    code: &Code,
    receiver: Option<Value>,
    args: *const Value,
    nargs: usize,
    params: *mut Value,
) -> PyResult<bool> {
    if !code.has_flags(CodeFlags::JS)
        || !code.has_flags(CodeFlags::VARARGS)
        || code.has_flags(CodeFlags::VARKEYWORDS)
        || code.has_flags(CodeFlags::JS_ARGUMENTS)
        || code.kwonly() != 0
    {
        return Ok(false);
    }
    let argcount = code.argcount();
    let lead = usize::from(receiver.is_some());
    let argc = code.has_flags(CodeFlags::JS_ARGC);
    if argcount < lead || code.param_count() != argcount + 1 + usize::from(argc) {
        return Ok(false);
    }
    let fixed = (argcount - lead).min(nargs);
    let this = receiver.unwrap_or(Value::UNDEFINED);
    // SAFETY: caller contract: `nargs` readable values, unchanged until written below.
    let rest = unsafe {
        with_rooted(rt, this, args, nargs, |rt| {
            list::from_slice(rt, slice::from_raw_parts(args.add(fixed), nargs - fixed))
        })
    }?;
    // SAFETY: caller contract. The rest values are in the array before anything is written
    // (the parameter slots may overlap them); a memmove for the positional overlap. Nothing
    // collects from here to the frame push.
    unsafe {
        let supplied = match receiver {
            Some(this) => {
                prepend_receiver(params, args, fixed, this);
                fixed + 1
            }
            None => {
                if !ptr::eq(params, args) {
                    ptr::copy(args, params, fixed);
                }
                fixed
            }
        };
        slice::from_raw_parts_mut(params.add(supplied), argcount - supplied).fill(Value::UNDEFINED);
        params.add(argcount).write(rest);
        if argc {
            let this_slot = usize::from(code.has_flags(CodeFlags::JS_THIS) || code.has_flags(CodeFlags::METHOD));
            params.add(argcount + 1).write(argc_value((nargs + lead).saturating_sub(this_slot)));
        }
    }
    Ok(true)
}

/// [`bind`] of a Python call straight into the frame's parameter slots `params`, without
/// temporary roots, when every parameter takes a positional argument, a keyword argument
/// whose (interned) name is the parameter's own name object, a positional default, a
/// keyword-only default found by identity as the next entry of `__kwdefaults__` (as
/// `MAKE_FUNCTION` builds it, in parameter order under the interned names), the positional
/// arguments past them as `*args`, or a new `**kwargs` dict holding the keywords no parameter
/// is named by. `false` otherwise, with the arguments untouched: the general binder then
/// decides (a keyword equal to a parameter's name but another string object, more than
/// [`FAST_KEYWORDS`] keywords, a renamed or reordered `__kwdefaults__`, extra positional
/// arguments without `*args`, missing or duplicate ones and their errors).
///
/// The only allocations are the `*args` tuple and the `**kwargs` dict and its entries, after
/// every check and before any argument moves; they run no Python (`str` keys) and the heap
/// does not move objects, so the defaults read before them stay valid.
///
/// # Safety
/// `params` has room for the code's parameters; `args` holds `nargs` readable values (the
/// last `len(kwnames)` named by `kwnames`), the caller's rooted call window or rooted scratch,
/// which may overlap `params`.
#[inline(never)]
unsafe fn bind_defaults(
    rt: &mut Rt,
    function: Gc<Function>,
    code: &Code,
    receiver: Option<Value>,
    args: *const Value,
    nargs: usize,
    kwnames: Value,
    params: *mut Value,
) -> PyResult<bool> {
    let argcount = code.argcount();
    let kwonly = code.kwonly();
    let total = argcount + kwonly;
    let names = Gc::<Tuple>::exact(kwnames);
    let names = names.as_ref().map_or(&[][..], tuple::as_slice);
    if names.len() > FAST_KEYWORDS || names.len() > nargs {
        return Ok(false);
    }
    let positional = nargs - names.len();
    let lead = usize::from(receiver.is_some());
    let given = positional + lead;
    // Positional arguments past the parameters go to `*args`; a receiver that no parameter
    // takes (it would lead `*args`) is the general binder's.
    let var_positional = code.has_flags(CodeFlags::VARARGS);
    if given > argcount && (!var_positional || argcount < lead) {
        return Ok(false);
    }
    let filled = given.min(argcount);
    // The parameter each keyword names, by identity with the interned parameter name; a
    // keyword equal to no parameter's name past the positional-only ones goes to `**kwargs`
    // (`EXTRA`).
    let param_name = |slot: usize| code.slot_name(code.param_base() + slot);
    let var_keyword = code.has_flags(CodeFlags::VARKEYWORDS);
    let mut targets = [0_usize; FAST_KEYWORDS];
    for (index, &name) in names.iter().enumerate() {
        let slot = match (code.posonly().max(filled)..total).find(|&slot| param_name(slot) == name) {
            Some(slot) => slot,
            None if var_keyword && !names_a_parameter(code, name) => EXTRA,
            None => return Ok(false),
        };
        if slot != EXTRA && targets[..index].contains(&slot) {
            return Ok(false);
        }
        targets[index] = slot;
    }
    let targets = &targets[..names.len()];
    let defaults = Gc::<Tuple>::downcast(function.defaults());
    let defaults = defaults.as_ref().map_or(&[][..], tuple::as_slice);
    let first_default = argcount.checked_sub(defaults.len());
    if !(given..argcount).all(|slot| targets.contains(&slot) || first_default.is_some_and(|first| slot >= first)) {
        return Ok(false);
    }
    // Each keyword-only parameter's default: the next entry of `__kwdefaults__` (which lists
    // only the parameters that have one) when it is that parameter's; a parameter without
    // one needs its keyword argument.
    if kwonly > FAST_KWONLY {
        return Ok(false);
    }
    let mut kwonly_defaults = [Value::UNBOUND; FAST_KWONLY];
    if kwonly != 0 {
        let kwdefaults = Gc::<Dict>::downcast(function.kwdefaults());
        let mut entry = 0;
        for (index, default) in kwonly_defaults.iter_mut().enumerate().take(kwonly) {
            let slot = argcount + index;
            if let Some(value) = kwdefaults.and_then(|kwdefaults| dict::identical_entry(kwdefaults, entry, param_name(slot))) {
                *default = value;
                entry += 1;
            } else if !targets.contains(&slot) {
                return Ok(false);
            }
        }
    }
    // The positional arguments past the parameters, read before anything is written.
    let var_args = if given > argcount {
        let this = receiver.unwrap_or(Value::UNDEFINED);
        // SAFETY: caller contract: `nargs` readable values; `argcount >= lead` (above).
        Some(unsafe {
            with_rooted(rt, this, args, nargs, |rt| {
                tuple::from_slice(rt, slice::from_raw_parts(args.add(argcount - lead), given - argcount))
            })
        }?)
    } else {
        None
    };
    let kwargs = if var_keyword {
        let kwargs = dict::new(rt)?;
        let dict = Gc::<Dict>::exact(kwargs).expect("a fresh dict");
        for (index, &name) in names.iter().enumerate() {
            if targets[index] == EXTRA {
                // SAFETY: caller contract: the keyword values are readable and untouched yet.
                let value = unsafe { args.add(positional + index).read() };
                // A `str` key hashes and compares natively: no Python runs.
                dict::setitem(rt, dict, name, value)?;
            }
        }
        Some(kwargs)
    } else {
        None
    };
    // SAFETY: caller contract. The keyword values are read before anything is written (the
    // parameter slots may overlap them); a native-stack array keeps them visible to the
    // conservative scan. Then a memmove for the positional overlap and the values past them.
    // Nothing collects from here to the frame push, and the allocation above ran no Python,
    // so `__defaults__` and `__kwdefaults__` still hold the values checked.
    unsafe {
        let mut values = [Value::UNBOUND; FAST_KEYWORDS];
        for (index, value) in values.iter_mut().enumerate().take(names.len()) {
            *value = args.add(positional + index).read();
        }
        let copied = filled - lead;
        match receiver {
            Some(receiver) => prepend_receiver(params, args, copied, receiver),
            None if !ptr::eq(params, args) => ptr::copy(args, params, copied),
            None => {}
        }
        for slot in given..argcount {
            let default = first_default.and_then(|first| defaults.get(slot.wrapping_sub(first)));
            let default = default.copied().unwrap_or(Value::UNBOUND);
            params.add(slot).write(default);
        }
        params.add(argcount).copy_from_nonoverlapping(kwonly_defaults.as_ptr(), kwonly);
        for (&slot, &value) in targets.iter().zip(&values) {
            if slot != EXTRA {
                params.add(slot).write(value);
            }
        }
        let mut next = total;
        if var_positional {
            params.add(next).write(var_args.unwrap_or(rt.shared().consts.empty_tuple));
            next += 1;
        }
        if let Some(kwargs) = kwargs {
            params.add(next).write(kwargs);
            next += 1;
        }
        debug_assert_eq!(next, code.param_count(), "parameter layout");
    }
    Ok(true)
}

/// The most keywords [`bind_defaults`] places; a call passing more takes the general binder.
const FAST_KEYWORDS: usize = 8;
/// [`bind_defaults`]' target of a keyword that `**kwargs` collects.
const EXTRA: usize = usize::MAX;

/// Whether the `str` keyword `name` equals the name of a parameter of `code` that takes
/// keywords (past the positional-only ones): such a keyword is no `**kwargs` entry.
fn names_a_parameter(code: &Code, name: Value) -> bool {
    let Some(name) = Gc::<Str>::exact(name) else { return true };
    (code.posonly()..code.argcount() + code.kwonly()).any(|slot| {
        Gc::<Str>::exact(code.slot_name(code.param_base() + slot)).is_none_or(|param| string::eq(param, name))
    })
}

/// The most keyword-only parameters [`bind_defaults`] binds.
const FAST_KWONLY: usize = 16;

/// [`bind`]'s generator target: writes `params` to `object`'s slot image from slot `base`.
/// Out of line, so that the barriered stores do not crowd the frame target's binding.
#[inline(never)]
fn write_image(rt: &Rt, object: AnyGen, base: usize, params: &[Value]) {
    object.bind_args(rt, base, params.len(), None, params);
}

/// The binding rules (CPython's `initialize_locals`) from `inputs` into `params` (the
/// parameter slots in `co_varnames` order, all `UNBOUND` on entry).
fn bind_params(
    rt: &mut Rt,
    function: Gc<Function>,
    code: &Code,
    inputs: &[Value],
    kwnames: Value,
    params: &mut abi::RootSlots<'_>,
) -> PyResult<()> {
    if code.has_flags(CodeFlags::JS) {
        return bind_js_params(rt, function, code, inputs, kwnames, params);
    }
    let argcount = code.argcount();
    let posonly = code.posonly();
    let total = argcount + code.kwonly();
    let varargs = code.has_flags(CodeFlags::VARARGS);
    let kwtuple = Gc::<Tuple>::exact(kwnames);
    let kwcount = kwtuple.map_or(0, tuple::len);
    let npos = inputs.len() - kwcount;
    // The qualified name is formatted only when an error is reported.
    let qualname = || text_of(function.field(FunctionField::QualName));
    let param_name = |index: usize| code.slot_name(code.param_base() + index);

    let kwdict = if code.has_flags(CodeFlags::VARKEYWORDS) {
        let dict = dict::new(rt)?;
        params.set(total + usize::from(varargs), dict);
        Gc::<Dict>::exact(dict)
    } else {
        None
    };
    let copied = npos.min(argcount);
    params.copy_from_slice(0, &inputs[..copied]);
    if varargs {
        params.set(total, tuple::from_slice(rt, &inputs[copied..npos])?);
    }

    if let Some(kwtuple) = kwtuple {
        for index in 0..kwcount {
            let keyword = tuple::item(kwtuple, index);
            let value = inputs[npos + index];
            let Some(key) = Gc::<Str>::downcast(keyword) else {
                let qualname = qualname();
                return Err(rt.raise(
                    Exc::TypeError,
                    format_args!("{qualname}() keywords must be strings"),
                ));
            };
            // Two distinct interned strings differ: such a pair needs no comparison call.
            let key_interned = string::is_interned(key);
            let found = (posonly..total).find(|&slot| {
                let name = param_name(slot);
                name == keyword
                    || Gc::<Str>::downcast(name).is_some_and(|name| {
                        !(key_interned && string::is_interned(name)) && string::eq(name, key)
                    })
            });
            if let Some(slot) = found {
                if !params[slot].is_unbound() {
                    let keyword = key.to_string();
                    let qualname = qualname();
                    return Err(rt.raise(
                        Exc::TypeError,
                        format_args!("{qualname}() got multiple values for argument '{keyword}'"),
                    ));
                }
                params.set(slot, value);
                continue;
            }
            if let Some(kwdict) = kwdict {
                dict::setitem(rt, kwdict, keyword, value)?;
                continue;
            }
            return Err(unexpected_keyword(
                rt,
                (posonly, total),
                &qualname(),
                kwtuple,
                key,
                &param_name,
            ));
        }
    }

    if npos > argcount && !varargs {
        cold_path();
        return Err(too_many_positional(
            rt,
            code,
            function,
            &qualname(),
            npos,
            params,
        ));
    }

    if npos < argcount {
        let defaults = Gc::<Tuple>::downcast(function.defaults());
        let defcount = defaults.map_or(0, tuple::len) as isize;
        let first_default = argcount as isize - defcount;
        let missing = (npos as isize..first_default)
            .filter(|&slot| params[slot as usize].is_unbound())
            .count();
        if missing > 0 {
            cold_path();
            let names = missing_names(code, params, 0, first_default.max(0) as usize);
            return Err(missing_arguments(rt, &qualname(), "positional", &names));
        }
        if let Some(defaults) = defaults {
            let start = if copied as isize > first_default {
                copied as isize - first_default
            } else {
                0
            };
            for index in start..defcount {
                let slot = (first_default + index) as usize;
                if params[slot].is_unbound() {
                    params.set(slot, tuple::item(defaults, index as usize));
                }
            }
        }
    }

    if code.kwonly() > 0 {
        let kwdefaults = Gc::<Dict>::downcast(function.kwdefaults());
        let mut missing = false;
        for (slot, param) in params.cells().iter().enumerate().take(total).skip(argcount) {
            if !param.get().is_unbound() {
                continue;
            }
            if let Some(kwdefaults) = kwdefaults
                && let Some(default) = dict::lookup(rt, kwdefaults, param_name(slot))?
            {
                param.set(default);
                continue;
            }
            missing = true;
        }
        if missing {
            cold_path();
            let names = missing_names(code, params, argcount, total);
            return Err(missing_arguments(rt, &qualname(), "keyword-only", &names));
        }
    }
    Ok(())
}

/// The `JavaScript` binding rules (`CodeFlags::JS`) from `inputs` into `params` (all
/// `UNBOUND` on entry). For `JS_THIS` code `inputs[0]` is already `this` ([`bind`]).
///
/// Missing positional parameters are `undefined` (default-value expressions run in the
/// prologue), excess ones are dropped unless a rest parameter (`VARARGS`) collects them as a
/// `list` (a `JavaScript` array). Keyword arguments from Python callers match parameter
/// names.
fn bind_js_params(
    rt: &mut Rt,
    function: Gc<Function>,
    code: &Code,
    inputs: &[Value],
    kwnames: Value,
    params: &mut abi::RootSlots<'_>,
) -> PyResult<()> {
    let argcount = code.argcount();
    let total = argcount + code.kwonly();
    let kwtuple = Gc::<Tuple>::exact(kwnames);
    let kwcount = kwtuple.map_or(0, tuple::len);
    let npos = inputs.len() - kwcount;
    let copied = npos.min(argcount);
    params.copy_from_slice(0, &inputs[..copied]);
    if code.has_flags(CodeFlags::VARARGS) {
        params.set(total, list::from_slice(rt, &inputs[copied..npos])?);
    }
    if code.has_flags(CodeFlags::JS_ARGUMENTS) {
        let this = usize::from(code.has_flags(CodeFlags::JS_THIS) || code.has_flags(CodeFlags::METHOD));
        let args = crate::js_runtime::original_arguments(rt, &inputs[this.min(npos)..npos])?;
        params.set(params.len() - 1, args);
    } else if code.has_flags(CodeFlags::JS_ARGC) {
        let this = usize::from(code.has_flags(CodeFlags::JS_THIS) || code.has_flags(CodeFlags::METHOD));
        params.set(params.len() - 1, argc_value(npos.saturating_sub(this)));
    }
    if let Some(kwtuple) = kwtuple {
        let param_name = |index: usize| code.slot_name(code.param_base() + index);
        for index in 0..kwcount {
            let keyword = tuple::item(kwtuple, index);
            let key = Gc::<Str>::downcast(keyword);
            let found = (0..total).find(|&slot| {
                let name = param_name(slot);
                name == keyword
                    || key.is_some_and(|key| {
                        Gc::<Str>::downcast(name).is_some_and(|name| string::eq(name, key))
                    })
            });
            let (Some(slot), Some(_)) = (found, key) else {
                let qualname = text_of(function.field(FunctionField::QualName));
                let Some(key) = key else {
                    return Err(rt.raise(
                        Exc::TypeError,
                        format_args!("{qualname}() keywords must be strings"),
                    ));
                };
                return Err(unexpected_keyword(
                    rt,
                    (code.posonly(), total),
                    &qualname,
                    kwtuple,
                    key,
                    &param_name,
                ));
            };
            params.set(slot, inputs[npos + index]);
        }
    }
    for param in params.cells().iter().take(total) {
        if param.get().is_unbound() {
            param.set(Value::UNDEFINED);
        }
    }
    Ok(())
}

/// `'name'` for every unbound parameter in `start..end`.
fn missing_names(code: &Code, params: &[Value], start: usize, end: usize) -> Vec<String> {
    (start..end)
        .filter(|&slot| params[slot].is_unbound())
        .map(|slot| format!("'{}'", text_of(code.slot_name(code.param_base() + slot))))
        .collect()
}

/// `f() missing N required KIND argument(s): 'a', 'b', and 'c'`.
pub(crate) fn missing_arguments(rt: &mut Rt, qualname: &str, kind: &str, names: &[String]) -> Raised {
    let listed = match names {
        [one] => one.clone(),
        [first, second] => format!("{first} and {second}"),
        [head @ .., before_last, last] => format!("{}, {before_last}, and {last}", head.join(", ")),
        [] => String::new(),
    };
    let plural = if names.len() == 1 { "" } else { "s" };
    rt.raise(
        Exc::TypeError,
        format_args!(
            "{qualname}() missing {} required {kind} argument{plural}: {listed}",
            names.len()
        ),
    )
}

/// `f() takes N positional argument(s) but M were given` (CPython's `too_many_positional`).
fn too_many_positional(
    rt: &mut Rt,
    code: &Code,
    function: Gc<Function>,
    qualname: &str,
    given: usize,
    params: &[Value],
) -> Raised {
    let argcount = code.argcount();
    let kwonly_given = params[argcount..argcount + code.kwonly()]
        .iter()
        .filter(|value| !value.is_unbound())
        .count();
    let defcount = Gc::<Tuple>::downcast(function.defaults()).map_or(0, tuple::len);
    too_many_positional_error(rt, qualname, (argcount, defcount), given, kwonly_given)
}

/// [`too_many_positional`] from the counts: `argcount` positional parameters, the last
/// `defcount` of them with defaults, `given` positional arguments and `kwonly_given`
/// keyword-only ones.
pub(crate) fn too_many_positional_error(
    rt: &mut Rt,
    qualname: &str,
    (argcount, defcount): (usize, usize),
    given: usize,
    kwonly_given: usize,
) -> Raised {
    let (signature, plural) = if defcount > 0 {
        (
            format!(
                "from {} to {argcount}",
                argcount as isize - defcount as isize
            ),
            true,
        )
    } else {
        (argcount.to_string(), argcount != 1)
    };
    let mut kwonly_text = String::new();
    if kwonly_given > 0 {
        let _ = write!(
            kwonly_text,
            " positional argument{} (and {kwonly_given} keyword-only argument{})",
            if given == 1 { "" } else { "s" },
            if kwonly_given == 1 { "" } else { "s" },
        );
    }
    let verb = if given == 1 && kwonly_given == 0 {
        "was"
    } else {
        "were"
    };
    let s = if plural { "s" } else { "" };
    rt.raise(
        Exc::TypeError,
        format_args!("{qualname}() takes {signature} positional argument{s} but {given}{kwonly_text} {verb} given"),
    )
}

/// The error for a keyword no parameter accepts: positional-only names passed by keyword, or
/// `f() got an unexpected keyword argument 'k'` with CPython's "Did you mean" suggestion.
/// `posonly` of the `total` named parameters (`param_name(index)`) are positional-only.
pub(crate) fn unexpected_keyword(
    rt: &mut Rt,
    (posonly, total): (usize, usize),
    qualname: &str,
    kwtuple: Gc<Tuple>,
    key: Gc<Str>,
    param_name: &dyn Fn(usize) -> Value,
) -> Raised {
    if posonly > 0 {
        let mut conflicts = Vec::new();
        for slot in 0..posonly {
            let name = param_name(slot);
            for index in 0..tuple::len(kwtuple) {
                let keyword = tuple::item(kwtuple, index);
                let equal = keyword == name
                    || matches!((Gc::<Str>::downcast(keyword), Gc::<Str>::downcast(name)), (Some(a), Some(b)) if string::eq(a, b));
                if equal {
                    conflicts.push(text_of(keyword));
                }
            }
        }
        if !conflicts.is_empty() {
            let names = conflicts.join(", ");
            return rt.raise(
                Exc::TypeError,
                format_args!("{qualname}() got some positional-only arguments passed as keyword arguments: '{names}'"),
            );
        }
    }
    let keyword = key.to_string();
    let candidates: Vec<String> = (posonly..total)
        .map(|slot| text_of(param_name(slot)))
        .collect();
    match suggestion(&keyword, &candidates) {
        Some(close) => rt.raise(
            Exc::TypeError,
            format_args!("{qualname}() got an unexpected keyword argument '{keyword}'. Did you mean '{close}'?"),
        ),
        None => rt.raise(Exc::TypeError, format_args!("{qualname}() got an unexpected keyword argument '{keyword}'")),
    }
}

/// Cost of inserting or deleting a byte in [`levenshtein`].
const MOVE_COST: usize = 2;
/// Cost of substituting a byte by the same letter in the other case.
const CASE_COST: usize = 1;
/// Longer strings are never suggested.
const MAX_STRING_SIZE: usize = 40;
/// Larger candidate lists give no suggestion.
const MAX_CANDIDATES: usize = 750;

/// Finds the closest spelling suggestion.
///
/// CPython's `_Py_CalculateSuggestions`: the closest candidate within a third of the
/// characters involved, or `None` (the `Did you mean 'x'?` of unexpected-keyword and
/// attribute errors; candidates are `&str` or `String`).
pub fn suggestion<'a, S: AsRef<str>>(name: &str, candidates: &'a [S]) -> Option<&'a str> {
    if candidates.len() >= MAX_CANDIDATES {
        return None;
    }
    let mut best: Option<(&str, usize)> = None;
    for candidate in candidates.iter().map(AsRef::as_ref) {
        if candidate == name {
            continue;
        }
        let limit = (name.len() + candidate.len() + 3) * MOVE_COST / 6;
        let limit = best.map_or(limit, |(_, distance)| limit.min(distance.saturating_sub(1)));
        let distance = levenshtein(name.as_bytes(), candidate.as_bytes(), limit);
        if distance > limit {
            continue;
        }
        if best.is_none_or(|(_, current)| distance < current) {
            best = Some((candidate, distance));
        }
    }
    best.map(|(candidate, _)| candidate)
}

/// The substitution cost of CPython's suggestion metric.
const fn substitution_cost(a: u8, b: u8) -> usize {
    if a == b {
        0
    } else if a.eq_ignore_ascii_case(&b) {
        CASE_COST
    } else {
        MOVE_COST
    }
}

/// CPython's `levenshtein_distance`: weighted edit distance over UTF-8 bytes, or
/// `max_cost + 1` once it is certain to exceed `max_cost`.
fn levenshtein(a: &[u8], b: &[u8], max_cost: usize) -> usize {
    let prefix = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let (a, b) = (&a[prefix..], &b[prefix..]);
    let suffix = a
        .iter()
        .rev()
        .zip(b.iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    let (a, b) = (&a[..a.len() - suffix], &b[..b.len() - suffix]);
    if a.is_empty() || b.is_empty() {
        return (a.len() + b.len()) * MOVE_COST;
    }
    if a.len() > MAX_STRING_SIZE || b.len() > MAX_STRING_SIZE {
        return max_cost + 1;
    }
    let (a, b) = if b.len() < a.len() { (b, a) } else { (a, b) };
    if (b.len() - a.len()) * MOVE_COST > max_cost {
        return max_cost + 1;
    }
    let mut row: Vec<usize> = (1..=a.len()).map(|index| index * MOVE_COST).collect();
    let mut result = 0;
    for (b_index, &code) in b.iter().enumerate() {
        let mut distance = b_index * MOVE_COST;
        result = distance;
        let mut minimum = usize::MAX;
        for (index, &byte) in a.iter().enumerate() {
            let substitute = distance + substitution_cost(code, byte);
            distance = row[index];
            let insert_delete = result.min(distance) + MOVE_COST;
            result = insert_delete.min(substitute);
            row[index] = result;
            minimum = minimum.min(result);
        }
        if minimum > max_cost {
            return max_cost + 1;
        }
    }
    result
}
