//! Globals, namespace mappings, attributes, subscripts, iteration and import handlers.
#![expect(
    non_snake_case,
    reason = "handler bodies are named after their opcodes"
)]
use super::attrs_cached;
use super::globals_cached::specialise_global;
use super::items_cached::constant_key_hit;
use crate::cell::ClosureCell;
use crate::code::{self, attr_site, global_site, running_code};
use crate::frame::{self, AfterCall, header};
use crate::function::{Function, frame_function};
use crate::operand::Operands;
use crate::quicken;
use crate::slow::{generic, slow};
use crate::{VmThread, call, import};
use abi::{Ctl, FUNC_SLOT, St, Thread, Value};
use compiler::{CellSource, IterSite, NameIdx};
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::slice::Slice;
use objects::string::Str;
use objects::tuple::{self, Tuple};
use objects::{
    BuiltinType, Exc, Gc, PyResult, Rt, Slot, TypeFlags, attribute, attrs, container, intern, mro,
    slots, to_abi, unit_to_abi,
};

// The frame and its function are live for the entire instruction and its slow path.
const unsafe fn function_at<'a>(base: *mut Value) -> &'a Function {
    // SAFETY: live frame header contains its exact Python function.
    unsafe { frame_function(header(base, FUNC_SLOT)) }
}
unsafe fn frame_locals(base: *mut Value) -> Value {
    // SAFETY: namespace opcodes run only in code with a reserved locals slot.
    let slot = unsafe { function_at(base) }
        .code()
        .locals_slot()
        .expect("namespace frame");
    // SAFETY: the compiler reserves the locals slot inside this live frame.
    unsafe { *base.add(slot) }
}
fn str_lookup(mapping: Value, name: Value) -> Option<Value> {
    Gc::<Dict>::exact(mapping).and_then(|mapping| {
        dict::get_str(mapping, Gc::<Str>::downcast(name).expect("verified name"))
    })
}
fn mapping_lookup(rt: &mut Rt, mapping: Value, name: Value) -> PyResult<Option<Value>> {
    if let Some(mapping) = Gc::<Dict>::exact(mapping) {
        return dict::lookup(rt, mapping, name);
    }
    match container::getitem(rt, mapping, name) {
        Ok(value) => Ok(Some(value)),
        Err(_) if rt.catch(Exc::KeyError) => Ok(None),
        Err(raised) => Err(raised),
    }
}
fn missing_name(rt: &mut Rt, name: Value) -> objects::Raised {
    let _ = rt.raise(
        Exc::NameError,
        format_args!(
            "name '{}' is not defined",
            *Gc::<Str>::downcast(name).expect("name")
        ),
    );
    let exception = rt.take_exception();
    let result = intern::intern_static(rt, "name")
        .and_then(|key| attribute::setattr(rt, exception, key, name));
    match result {
        Ok(()) => rt.raise_value(exception),
        Err(raised) => raised,
    }
}
fn global_lookup(rt: &mut Rt, function: &Function, name: Value) -> PyResult<Value> {
    if let Some(value) = mapping_lookup(rt, function.globals(), name)? {
        return Ok(value);
    }
    builtin_lookup(rt, function, name)
}

fn name_fallback(rt: &mut Rt, function: &Function, name: Value) -> PyResult<Value> {
    let globals = Gc::<Dict>::downcast(function.globals()).expect("globals dict family");
    if let Some(value) = dict::lookup(rt, globals, name)? {
        return Ok(value);
    }
    builtin_lookup(rt, function, name)
}

fn builtin_lookup(rt: &mut Rt, function: &Function, name: Value) -> PyResult<Value> {
    mapping_lookup(rt, function.builtins(), name)?.ok_or_else(|| missing_name(rt, name))
}

/// Loads a global, falling back to the frame's captured builtins mapping.
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn LOAD_GLOBAL(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: verified site and live frame.
    let (name, function) = unsafe { ((*global_site(st, o.d())).name, function_at(st.base)) };
    let found = if function.globals().is_dict() {
        str_lookup(function.globals(), name).or_else(|| str_lookup(function.builtins(), name))
    } else {
        None
    };
    let value = if let Some(value) = found {
        // Phase 6 (caches.md §4): an inline hit may specialise to `LOAD_GLOBAL_CACHED`.
        // SAFETY: verified site; `o.start()` is this instruction.
        unsafe {
            let site = global_site(st, o.d());
            if quicken::due(&raw mut (*site).state) {
                specialise_global(
                    st.th,
                    o.start(),
                    site,
                    function.globals(),
                    function.builtins(),
                );
            }
        }
        value
    } else {
        slow!(st, o, load_global(st.th, name))
    };
    // SAFETY: verified destination.
    unsafe { st.w(o.a(), value) };
    Ctl::Next
}

macro_rules! namespace_store {
    ($op:ident, $helper:ident, $name:expr) => {
        #[doc = concat!("Implements `", stringify!($op), "` with the namespace mapping protocol.")]
        /// # Safety
        /// Handler-body contract.
        #[inline(always)]
        pub unsafe fn $op(st: &mut St, o: impl Operands) -> Ctl {
            // SAFETY: all operands are verified before this instruction is run.
            let (name, value) = unsafe { ($name(st, o), st.r(o.a())) };
            let _ = slow!(st, o, $helper(st.th, name, value));
            Ctl::Next
        }
    };
}
#[inline(always)]
unsafe fn global_name(st: &St, o: impl Operands) -> Value {
    // SAFETY: verified global site.
    unsafe { (*global_site(st, o.d())).name }
}
#[inline(always)]
unsafe fn local_name(st: &St, o: impl Operands) -> Value {
    // SAFETY: verified name index.
    unsafe { running_code(st).name_at(NameIdx::new(o.d() as u32)) }
}
namespace_store!(STORE_GLOBAL, store_global, global_name);
namespace_store!(STORE_NAME, store_name, local_name);
macro_rules! namespace_delete {
    ($op:ident, $helper:ident, $name:expr) => {
        #[doc = concat!("Deletes a namespace binding for `", stringify!($op), "`.")]
        /// # Safety
        /// Handler-body contract.
        #[inline(always)]
        pub unsafe fn $op(st: &mut St, o: impl Operands) -> Ctl {
            // SAFETY: verified name/site operand.
            let name = unsafe { $name(st, o) };
            let _ = slow!(st, o, $helper(st.th, name));
            Ctl::Next
        }
    };
}
namespace_delete!(DELETE_GLOBAL, delete_global, global_name);
namespace_delete!(DELETE_NAME, delete_name, local_name);

/// Loads a module/class name through locals, globals, then builtins.
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn LOAD_NAME(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: verified name operand.
    let name = unsafe { local_name(st, o) };
    let value = slow!(st, o, load_name(st.th, name));
    // SAFETY: verified destination.
    unsafe { st.w(o.a(), value) };
    Ctl::Next
}
/// Exposes the locals mapping of module and class frames.
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn LOAD_LOCALS(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: nonoptimized code reserves a locals mapping slot.
    let value = unsafe { frame_locals(st.base) };
    let value = if value.is_none() {
        slow!(st, o, no_locals(st.th))
    } else {
        value
    };
    // SAFETY: verified destination.
    unsafe { st.w(o.a(), value) };
    Ctl::Next
}
/// Loads a class-visible annotation name before falling back to globals.
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn LOAD_FROM_DICT_OR_GLOBALS(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: verified source and name operands.
    let (mapping, name) = unsafe {
        (
            st.r(o.b()),
            running_code(st).name_at(NameIdx::new(o.c() as u32)),
        )
    };
    let value = slow!(st, o, dict_or_globals(st.th, mapping, name));
    // SAFETY: verified destination.
    unsafe { st.w(o.a(), value) };
    Ctl::Next
}
/// Loads a class-visible name before falling back to its closure cell.
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn LOAD_FROM_DICT_OR_DEREF(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: verified X name, source mapping, and cell descriptor.
    let (mapping, name) = unsafe {
        let name = st.fetch().bits();
        (st.r(o.b()), running_code(st).name_at(NameIdx::new(name)))
    };
    let value = slow!(st, o, dict_or_deref(st.th, mapping, name, o.c()));
    // SAFETY: verified destination.
    unsafe { st.w(o.a(), value) };
    Ctl::Next
}

/// Loads an attribute through descriptors and __getattr__.
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn LOAD_ATTR(st: &mut St, o: impl Operands) -> Ctl {
    // Every path calls out after a warm-up counter update: generic variant only (D8).
    generic!(st, o);
    // SAFETY: verified object and attribute site.
    let (object, site) = unsafe { (st.r(o.b()), attr_site(st, o.c())) };
    // SAFETY: site is this verified instruction's live attribute record.
    let value = if unsafe { quicken::due(&raw mut (*site).state) } {
        slow!(
            st,
            o,
            attrs_cached::load_and_specialise(st.th, running_code(st), o.start(), site, object)
        )
    } else {
        // SAFETY: the site's name is immutable and rooted by the running code.
        let name = unsafe { (*site).name };
        slow!(st, o, load_attr(st.th, object, name))
    };
    // SAFETY: verified destination.
    unsafe { st.w(o.a(), value) };
    Ctl::Next
}
/// Sets an attribute through its descriptor protocol.
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn STORE_ATTR(st: &mut St, o: impl Operands) -> Ctl {
    // Every path calls out after a warm-up counter update: generic variant only (D8).
    generic!(st, o);
    // SAFETY: verified inputs, all read before calling Python.
    let (object, value, site) = unsafe { (st.r(o.b()), st.r(o.a()), attr_site(st, o.c())) };
    // SAFETY: site is this verified instruction's live attribute record.
    if unsafe { quicken::due(&raw mut (*site).state) } {
        let _ = slow!(
            st,
            o,
            attrs_cached::store_and_specialise(
                st.th,
                running_code(st),
                o.start(),
                site,
                object,
                value
            )
        );
    } else {
        // SAFETY: immutable name of the running code's site.
        let name = unsafe { (*site).name };
        let _ = slow!(st, o, store_attr(st.th, object, name, value));
    }
    Ctl::Next
}
/// Deletes an attribute through its descriptor protocol.
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn DELETE_ATTR(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: verified inputs.
    let (object, name) = unsafe { (st.r(o.a()), (*attr_site(st, o.c())).name) };
    let _ = slow!(st, o, delete_attr(st.th, object, name));
    Ctl::Next
}
/// Stages a method and receiver, without allocating bound methods on the descriptor path.
/// # Safety
/// Handler-body contract, including the three-slot method window.
#[inline(always)]
pub unsafe fn LOAD_METHOD(st: &mut St, o: impl Operands) -> Ctl {
    // Every path calls out after a warm-up counter update: generic variant only (D8).
    generic!(st, o);
    // SAFETY: verified inputs and output window.
    let (object, site) = unsafe { (st.r(o.b()), attr_site(st, o.c())) };
    let receiver = st.base.wrapping_add(o.a() + 2);
    // SAFETY: site is this verified instruction's live method record.
    let value = if unsafe { quicken::due(&raw mut (*site).state) } {
        slow!(
            st,
            o,
            attrs_cached::method_and_specialise(
                st.th,
                running_code(st),
                o.start(),
                site,
                object,
                receiver
            )
        )
    } else {
        // SAFETY: immutable site name.
        let name = unsafe { (*site).name };
        slow!(st, o, load_method(st.th, object, name, receiver))
    };
    // SAFETY: verified destination; the slow path wrote only the receiver on success.
    unsafe { st.w(o.a(), value) };
    Ctl::Next
}
/// The exact Python function in `slot` of `object`'s type (a plain `def __getitem__` and the
/// like), when it takes exactly `arity` positional arguments: the item protocols then run it
/// as a frame of this driver ([`frame::enter_py_above`]) instead of through a nested driver.
///
/// # Safety
/// `st.th` is the running runtime.
#[inline(always)]
pub(super) unsafe fn python_dunder(
    st: &St,
    object: Value,
    slot: Slot,
    arity: usize,
) -> Option<Gc<Function>> {
    // SAFETY: caller contract; the probe reads type slots only.
    let rt = unsafe { &*st.th.cast::<Rt>() };
    let plan = slots::python_slot(rt, rt.type_of(object), slot)?;
    let function = Gc::<Function>::exact(plan.function)?;
    (usize::from(function.fast_arity()) == arity).then_some(function)
}

macro_rules! get_item {
    ($op:ident, $key:ident) => {
        #[doc = concat!("Subscript lookup for `", stringify!($op), "`.")]
        /// # Safety
        /// Handler-body contract.
        #[inline(always)]
        pub unsafe fn $op(st: &mut St, o: impl Operands) -> Ctl {
            // SAFETY: verified X site and input operands.
            let (object, key) = unsafe {
                let _ = st.fetch();
                (st.r(o.b()), st.$key(o.c()))
            };
            // SAFETY: `st.th` is the running runtime; the probes run no Python.
            if let Some(value) = constant_key_hit(unsafe { &*st.th.cast::<Rt>() }, object, key) {
                // SAFETY: verified destination.
                unsafe { st.w(o.a(), value) };
                return Ctl::Next;
            }
            // A constant slice of an exact list (`a[:]`, `a[::-1]`): straight to the list's
            // slice copy, without the subscript protocol.
            if let Some(list) = Gc::<List>::exact(object)
                && Gc::<Slice>::downcast(key).is_some()
            {
                let value = slow!(st, o, list_get_item(st.th, list, key));
                // SAFETY: verified destination.
                unsafe { st.w(o.a(), value) };
                return Ctl::Next;
            }
            // SAFETY: `st.th` is the running runtime.
            if let Some(getter) = unsafe { python_dunder(st, object, Slot::GetItem, 2) } {
                // SAFETY: exact arity 2; the X word is fetched.
                return unsafe {
                    frame::enter_py_above(st, o, getter, &[object, key], AfterCall::Write(o.a()))
                };
            }
            let value = slow!(st, o, get_item(st.th, object, key));
            // SAFETY: verified destination.
            unsafe { st.w(o.a(), value) };
            Ctl::Next
        }
    };
}
/// Subscript lookup with exact-container specialization after success.
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn GET_ITEM(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: handler-body contract; the implementation consumes the verified X word.
    unsafe { super::items_cached::canonical(st, o) }
}
get_item!(GET_ITEM_K, k);
macro_rules! set_item {
    ($op:ident, $key:ident) => {
        #[doc = concat!("Subscript assignment for `", stringify!($op), "`.")]
        /// # Safety
        /// Handler-body contract.
        #[inline(always)]
        pub unsafe fn $op(st: &mut St, o: impl Operands) -> Ctl {
            // SAFETY: verified X site and all input operands.
            let (object, key, value) = unsafe {
                let _ = st.fetch();
                (st.r(o.b()), st.$key(o.c()), st.r(o.a()))
            };
            // A slice of an exact list (a constant, or a built slice that did not fuse with
            // its `BUILD_SLICE`): straight to the list's slice assignment.
            if let Some(list) = Gc::<List>::exact(object)
                && Gc::<Slice>::downcast(key).is_some()
            {
                let _ = slow!(st, o, list_set_item(st.th, list, key, value));
                return Ctl::Next;
            }
            // SAFETY: `st.th` is the running runtime.
            if let Some(setter) = unsafe { python_dunder(st, object, Slot::SetItem, 3) } {
                // SAFETY: exact arity 3; the X word is fetched; the result is discarded.
                return unsafe {
                    frame::enter_py_above(st, o, setter, &[object, key, value], AfterCall::Discard)
                };
            }
            let _ = slow!(st, o, set_item(st.th, object, key, value));
            Ctl::Next
        }
    };
}
set_item!(SET_ITEM, r);
set_item!(SET_ITEM_K, k);
/// Deletes a subscript, reading object from A and key from B.
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn DEL_ITEM(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: verified X site and inputs.
    let (object, key) = unsafe {
        let _ = st.fetch();
        (st.r(o.a()), st.r(o.b()))
    };
    let _ = slow!(st, o, del_item(st.th, object, key));
    Ctl::Next
}
/// Obtains an iterator, applying yield-from's coroutine restriction.
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn GET_ITER(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: verified X iterator site and input register.
    let (value, site) = unsafe {
        let site = st.fetch().bits() as usize;
        (st.r(o.d()), site)
    };
    let value = slow!(st, o, get_iter(st.th, value, site));
    // SAFETY: verified destination.
    unsafe { st.w(o.a(), value) };
    Ctl::Next
}
/// Advances an iterator and takes the polling loop back edge only on an item.
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn ITER_NEXT(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: handler-body contract; generic exhaustion and the back edge are preserved.
    unsafe { super::iter_cached::canonical(st, o) }
}
/// Calls the frame's __import__, preserving user replacements.
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn IMPORT_NAME(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: verified X name and input registers.
    let (name, level, fromlist) = unsafe {
        let index = st.fetch().bits();
        (
            running_code(st).name_at(NameIdx::new(index)),
            st.r(o.b()),
            st.r(o.c()),
        )
    };
    let value = slow!(st, o, import_name(st.th, name, level, fromlist));
    // SAFETY: verified destination.
    unsafe { st.w(o.a(), value) };
    Ctl::Next
}
/// Loads one from-import binding from the module staged at A+1.
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn IMPORT_FROM(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: verified import window and name index.
    let (module, name) = unsafe { (st.r(o.a() + 1), local_name(st, o)) };
    let value = slow!(st, o, import_from(st.th, module, name));
    // SAFETY: verified destination.
    unsafe { st.w(o.a(), value) };
    Ctl::Next
}
/// Imports all exported names into the current module's locals mapping.
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn IMPORT_STAR(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: verified source and module locals slot.
    let (module, locals) = unsafe { (st.r(o.a()), frame_locals(st.base)) };
    let _ = slow!(st, o, import_star(st.th, module, locals));
    Ctl::Next
}

macro_rules! rt_path {
    ($name:ident($($arg:ident: $ty:ty),*) $rt:ident => $body:expr) => {
        #[doc = concat!("Published slow path for `", stringify!($name), "`.")]
        /// # Safety
        /// The running thread has its frame and faulting PC published.
        #[cold]
        #[inline(never)]
        pub unsafe extern "C" fn $name(th: *mut Thread, $($arg: $ty),*) -> u64 {
            // SAFETY: the handler published the active interpreter state.
            let $rt = unsafe { Rt::from_thread(th) };
            $body
        }
    };
}
rt_path!(load_attr(object: Value, name: Value) rt => to_abi(attribute::getattr(rt, object, name)));
rt_path!(store_attr(object: Value, name: Value, value: Value) rt => unit_to_abi(attribute::setattr(rt, object, name, value)));
rt_path!(delete_attr(object: Value, name: Value) rt => unit_to_abi(attribute::delattr(rt, object, name)));
rt_path!(get_item(object: Value, key: Value) rt => to_abi(container::getitem(rt, object, key)));
rt_path!(set_item(object: Value, key: Value, value: Value) rt => unit_to_abi(container::setitem(rt, object, key, value)));
rt_path!(del_item(object: Value, key: Value) rt => unit_to_abi(container::delitem(rt, object, key)));
rt_path!(list_get_item(list: Gc<List>, key: Value) rt => to_abi(list::getitem(rt, list, key)));
rt_path!(list_set_item(list: Gc<List>, key: Value, value: Value) rt => unit_to_abi(list::setitem(rt, list, key, value)));
rt_path!(no_locals() rt => to_abi(Err(rt.raise(Exc::SystemError, "no locals found"))));
rt_path!(load_global(name: Value) rt => {
    // SAFETY: the published base has a live function header.
    let function = unsafe { function_at(rt.th.base) };
    to_abi(global_lookup(rt, function, name))
});
rt_path!(store_global(name: Value, value: Value) rt => {
    // SAFETY: the published base has a live function header.
    let globals = unsafe { function_at(rt.th.base) }.globals();
    unit_to_abi(dict::setitem(rt, Gc::<Dict>::downcast(globals).expect("globals dict family"), name, value))
});
rt_path!(delete_global(name: Value) rt => {
    // SAFETY: the published base has a live function header.
    let globals = unsafe { function_at(rt.th.base) }.globals();
    let result = dict::delitem(rt, Gc::<Dict>::downcast(globals).expect("globals dict family"), name);
    unit_to_abi(match result { Err(_) if rt.catch(Exc::KeyError) => Err(missing_name(rt, name)), other => other })
});
fn locals_mapping(rt: &mut Rt, operation: &str, name: Value) -> PyResult<Value> {
    // SAFETY: module/class code reserves a locals mapping slot.
    let locals = unsafe { frame_locals(rt.th.base) };
    if locals.is_none() {
        return Err(rt.raise(
            Exc::SystemError,
            format_args!(
                "no locals found when {operation} '{}'",
                *Gc::<Str>::downcast(name).expect("name")
            ),
        ));
    }
    Ok(locals)
}
rt_path!(load_name(name: Value) rt => {
    let result = (|| {
        let locals = locals_mapping(rt, "loading", name)?;
        if let Some(value) = mapping_lookup(rt, locals, name)? { return Ok(value); }
        // SAFETY: live frame header. LOAD_NAME bypasses overrides on the globals dict.
        name_fallback(rt, unsafe { function_at(rt.th.base) }, name)
    })();
    to_abi(result)
});
rt_path!(store_name(name: Value, value: Value) rt => {
    let result = locals_mapping(rt, "storing", name).and_then(|locals| container::setitem(rt, locals, name, value));
    unit_to_abi(result)
});
rt_path!(delete_name(name: Value) rt => {
    let result = locals_mapping(rt, "deleting", name).and_then(|locals| container::delitem(rt, locals, name));
    unit_to_abi(match result { Err(_) if rt.catch(Exc::KeyError) => Err(missing_name(rt, name)), other => other })
});
rt_path!(dict_or_globals(mapping: Value, name: Value) rt => {
    let result = (|| {
        if let Some(value) = mapping_lookup(rt, mapping, name)? { return Ok(value); }
        // SAFETY: live frame header.
        global_lookup(rt, unsafe { function_at(rt.th.base) }, name)
    })(); to_abi(result)
});
rt_path!(dict_or_deref(mapping: Value, name: Value, cell_index: usize) rt => {
    let result = (|| {
        if let Some(value) = mapping_lookup(rt, mapping, name)? { return Ok(value); }
        // SAFETY: published frame has an exact function and verified cell descriptor.
        let function = unsafe { function_at(rt.th.base) };
        let desc = function.code().cells()[cell_index];
        let cell = match desc.source {
            // SAFETY: descriptor's slot is inside the frame.
            CellSource::Slot(slot) => unsafe { *rt.th.base.add(slot as usize) },
            CellSource::Closure(index) => tuple::item(Gc::<Tuple>::downcast(function.closure()).expect("closure"), index as usize),
        };
        let value = Gc::<ClosureCell>::downcast(cell).expect("cell").get();
        if value.is_unbound() { return Err(rt.raise(Exc::NameError, format_args!("cannot access free variable '{}' where it is not associated with a value in enclosing scope", *Gc::<Str>::downcast(name).expect("name")))); }
        Ok(value)
    })(); to_abi(result)
});
/// Returns the generic F6 callee/receiver pair, respecting inline and real-dict shadowing.
pub fn method_lookup(rt: &mut Rt, object: Value, name: Value) -> PyResult<(Value, Value)> {
    let ty = rt.type_of(object);
    if ty.slot(Slot::GetAttribute) == rt.ty(BuiltinType::Object).slot(Slot::GetAttribute) {
        let found = mro::lookup_cached(rt, ty, Gc::<Str>::downcast(name).expect("name"));
        if let Some(method) =
            found.filter(|&value| rt.type_of(value).has_flags(TypeFlags::METHOD_DESCRIPTOR))
            && attrs::instance_attribute(rt, object, name)?.is_none()
        {
            return Ok((method, object));
        }
    }
    attribute::getattr(rt, object, name).map(|value| (value, Value::NO_SELF))
}
rt_path!(load_method(object: Value, name: Value, receiver: *mut Value) rt => {
    let result = method_lookup(rt, object, name).map(|(function, self_value)| {
        // SAFETY: verified F6 output slot, committed only after successful lookup.
        unsafe { receiver.write(self_value) };
        function
    });
    to_abi(result)
});

macro_rules! vm_path {
    ($name:ident($($arg:ident: $ty:ty),*) $vm:ident => $body:expr) => {
        #[doc = concat!("Published interpreter slow path for `", stringify!($name), "`.")]
        /// # Safety
        /// The current interpreter frame and PC are published.
        #[cold]
        #[inline(never)]
        pub unsafe extern "C" fn $name(th: *mut Thread, $($arg: $ty),*) -> u64 {
            // SAFETY: handler published this interpreter's active state.
            let $vm = unsafe { VmThread::from_thread(th) };
            $body
        }
    };
}
vm_path!(get_iter(value: Value, site: usize) vm => {
    // SAFETY: published live frame.
    let function = unsafe { function_at(vm.rt.th.base) };
    let code = function.code();
    let result = if code.iter_sites()[site].site == IterSite::YieldFrom && vm.rt.is_exact(value, BuiltinType::Coroutine) {
        if code.flags() & code::CO_ITERABLE_COROUTINE != 0 { Ok(value) } else { Err(vm.rt.raise(Exc::TypeError, "cannot 'yield from' a coroutine object in a non-coroutine generator")) }
    } else { container::iter(&mut vm.rt, value) };
    to_abi(result)
});
vm_path!(import_name(name: Value, level: Value, fromlist: Value) vm => {
    let result = (|| {
        // SAFETY: published live frame.
        let function = unsafe { function_at(vm.rt.th.base) };
        let key = intern::intern_static(&mut vm.rt, "__import__")?;
        let importer = mapping_lookup(&mut vm.rt, function.builtins(), key)?.ok_or_else(|| vm.rt.raise(Exc::ImportError, "__import__ not found"))?;
        let locals = if function.code().locals_slot().is_none() { Value::NONE } else {
            // SAFETY: nonoptimized code reserves a locals mapping slot.
            unsafe { frame_locals(vm.rt.th.base) }
        };
        if import::is_default_import(importer) {
            import::import_name(vm, name, function.globals(), locals, fromlist, level)
        } else {
            call::call_value(vm, importer, &[name, function.globals(), locals, fromlist, level], Value::NONE)
        }
    })(); to_abi(result)
});
vm_path!(import_from(module: Value, name: Value) vm => to_abi(import::import_from(vm, module, name)));
vm_path!(import_star(module: Value, locals: Value) vm => unit_to_abi(import::import_star(vm, module, locals)));
