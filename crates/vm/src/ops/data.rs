//! Data operations: locals, closure cells, scalar operations and container windows.
#![expect(
    non_snake_case,
    reason = "handler bodies are named after their opcodes"
)]

use abi::{CommonConst, Ctl, FUNC_SLOT, St, Thread, Value};
use compiler::CellSource;
use objects::string::Str;
use objects::tuple::Tuple;
use objects::{Exc, Gc, Rt, to_abi};

use crate::cell::{self, ClosureCell};
use crate::code::running_code;
use crate::frame::header;
use crate::function::frame_function;
use crate::operand::Operands;
use crate::slow::slow;
use crate::state::VmThread;

mod containers;
mod scalar;
mod unpack;

pub use containers::{
    BUILD_DICT, BUILD_DICT_SHAPE, BUILD_LIST, BUILD_SET, BUILD_SLICE, BUILD_STR, BUILD_TUPLE, DICT_SET, DICT_UPDATE,
    FORMAT_VALUE, LIST_APPEND, LIST_EXTEND, SET_ADD, SET_UPDATE,
};
pub use scalar::{
    BOOL, BR_CMP_VK, BR_CMP_VV, CMP_EQ, CMP_GE, CMP_GT, CMP_IN, CMP_IS, CMP_IS_NOT, CMP_K, CMP_LE,
    CMP_LT, CMP_NE, CMP_NOT_IN, INVERT, NEG, NOT, POS,
};
pub use unpack::{UNPACK, UNPACK_EX};

/// `LOAD_LOCAL A, D`: copies a bound local, raising with its source name when empty.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn LOAD_LOCAL(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: D is a verified frame register.
    let value = unsafe { st.r(o.d()) };
    if value.is_unbound() {
        let _ = slow!(st, o, local_error(st.th, o.d()));
        return Ctl::Raise;
    }
    // SAFETY: A is verified; no output is written on the error path.
    unsafe { st.w(o.a(), value) };
    Ctl::Next
}

/// `DELETE_LOCAL A`: clears a bound local, or raises the matching load error.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn DELETE_LOCAL(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: A is a verified frame register.
    if unsafe { st.r(o.a()) }.is_unbound() {
        let _ = slow!(st, o, local_error(st.th, o.a()));
        return Ctl::Raise;
    }
    // SAFETY: A is verified and was bound.
    unsafe { st.w(o.a(), Value::UNBOUND) };
    Ctl::Next
}

/// Resolves a cell, a lazy JS binding's raw slot value and index, or a captured value (its
/// closure entry, flagged `Some(usize::MAX)`: [`contents`] returns it as it is).
///
/// # Safety
/// Handler-body contract; `index` is a verified cell descriptor index.
#[inline(always)]
unsafe fn resolve_cell(st: &St, index: usize) -> (Value, Option<usize>) {
    // SAFETY: the K block and cell index belong to the verified running code.
    let code = unsafe { running_code(st) };
    // SAFETY: index is a verified U operand (H3).
    let source = unsafe { code.cells().get_unchecked(index) }.source;
    match source {
        // SAFETY: both local descriptors refer to a verified slot.
        CellSource::Slot(slot) => (unsafe { st.r(slot as usize) }, None),
        CellSource::LazySlot(slot) => (unsafe { st.r(slot as usize) }, Some(slot as usize)),
        CellSource::Closure(index) => (unsafe { closure_entry(st, index) }, None),
        // The verifier admits only reads of a captured value.
        CellSource::Value(index) => (unsafe { closure_entry(st, index) }, Some(CAPTURED_VALUE)),
    }
}

/// [`resolve_cell`]'s flag of a captured value.
const CAPTURED_VALUE: usize = usize::MAX;

/// Entry `index` of the running function's closure tuple.
///
/// # Safety
/// Handler-body contract; `index` is a verified free-variable index.
#[inline(always)]
unsafe fn closure_entry(st: &St, index: u32) -> Value {
    // SAFETY: an executing function has a live tuple with one entry per verified
    // free-variable index. Read the inline entry without loading the tuple length.
    unsafe {
        let function = frame_function(header(st.base, FUNC_SLOT));
        let closure = function.closure().as_ptr::<Tuple>();
        let items = closure.byte_add(Tuple::ITEMS_OFFSET).cast::<Value>();
        items.add(index as usize).read()
    }
}

#[inline(always)]
fn contents(raw: Value, lazy: Option<usize>) -> Value {
    if lazy == Some(CAPTURED_VALUE) {
        raw
    } else if lazy.is_some() {
        Gc::<ClosureCell>::downcast(raw).map_or(raw, |cell| cell.get())
    } else {
        // SAFETY: a non-lazy descriptor reads a live cell from an initialized frame slot
        // or the active closure. Only lazy slots may contain a raw binding value.
        unsafe { (&*raw.as_ptr::<ClosureCell>()).get() }
    }
}

/// `LOAD_CELL A, D`: reads a local cell or a free variable.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn LOAD_CELL(st: &mut St, o: impl Operands) -> Ctl {
    // One read of the descriptor decides the whole load.
    // SAFETY: D is a verified U operand and A a verified register; a slot or closure
    // descriptor names a live cell, and only a lazy slot may hold a raw binding value.
    let value = unsafe {
        match running_code(st).cells().get_unchecked(o.d()).source {
            // A captured value is the value: never empty, read with no further test.
            CellSource::Value(index) => {
                st.w(o.a(), closure_entry(st, index));
                return Ctl::Next;
            }
            CellSource::Closure(index) => (&*closure_entry(st, index).as_ptr::<ClosureCell>()).get(),
            CellSource::Slot(slot) => (&*st.r(slot as usize).as_ptr::<ClosureCell>()).get(),
            CellSource::LazySlot(slot) => contents(st.r(slot as usize), Some(slot as usize)),
        }
    };
    if value.is_unbound() {
        let _ = slow!(st, o, cell_error(st.th, o.d()));
        return Ctl::Raise;
    }
    // SAFETY: A is verified, and the cell was nonempty.
    unsafe { st.w(o.a(), value) };
    Ctl::Next
}

/// `STORE_CELL A, D`: stores through the cell's GC write barrier.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn STORE_CELL(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: A is a verified U operand and D a verified register (H1).
    let ((raw, lazy), value) = unsafe { (resolve_cell(st, o.a()), st.r(o.d())) };
    if let Some(slot) = lazy
        && Gc::<ClosureCell>::downcast(raw).is_none()
    {
        let value = if Gc::<ClosureCell>::downcast(value).is_some() {
            slow!(st, o, super::calls::make_cell(st.th, value))
        } else {
            value
        };
        // SAFETY: the lazy descriptor's local slot is verified.
        unsafe { st.w(slot, value) };
        return Ctl::Next;
    }
    // SAFETY: normal descriptors and boxed lazy descriptors both hold a cell.
    let cell = unsafe { Gc::<ClosureCell>::downcast(raw).unwrap_unchecked() };
    // SAFETY: th is the running runtime; set only stores and runs the nonallocating barrier.
    let rt = unsafe { Rt::from_thread(st.th) };
    cell::set(rt, cell, value);
    Ctl::Next
}

/// `DELETE_CELL A`: empties a nonempty cell, with local/free-variable errors on a miss.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn DELETE_CELL(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: A is a verified U operand.
    let (raw, lazy) = unsafe { resolve_cell(st, o.a()) };
    if contents(raw, lazy).is_unbound() {
        let _ = slow!(st, o, cell_error(st.th, o.a()));
        return Ctl::Raise;
    }
    if let Some(slot) = lazy
        && Gc::<ClosureCell>::downcast(raw).is_none()
    {
        // SAFETY: the lazy descriptor's local slot is verified.
        unsafe { st.w(slot, Value::UNBOUND) };
        return Ctl::Next;
    }
    // SAFETY: normal descriptors and boxed lazy descriptors both hold a cell.
    let cell = unsafe { Gc::<ClosureCell>::downcast(raw).unwrap_unchecked() };
    // SAFETY: th is the running runtime; the barrier cannot allocate or run Python.
    let rt = unsafe { Rt::from_thread(st.th) };
    cell::set(rt, cell, Value::UNBOUND);
    Ctl::Next
}

/// `LOAD_COMMON_CONST A, D`: loads an unshadowable builtin from the thread's table.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn LOAD_COMMON_CONST(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: the verifier checked D names a common constant.
    let id = unsafe { CommonConst::from_u8(o.d() as u8).unwrap_unchecked() };
    // SAFETY: th belongs to a VmThread; this accessor cannot allocate or run Python.
    let value = unsafe { VmThread::from_thread(st.th) }.common_const(id);
    // SAFETY: A is a verified register.
    unsafe { st.w(o.a(), value) };
    Ctl::Next
}

/// `COPY_RANGE A, B, C`: copies a register window with memmove semantics.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn COPY_RANGE(st: &mut St, o: impl Operands) -> Ctl {
    let (source, target) = (st.base.wrapping_add(o.b()), st.base.wrapping_add(o.a()));
    let count = o.c();
    // Volatile word loops, as in `ENTER`: `ptr::copy` becomes a `memmove` call (a stack frame
    // and a library call for a few slots). The direction keeps overlapping windows correct.
    if target <= source {
        for index in 0..count {
            // SAFETY: both C-slot windows are verified; a forward copy never overwrites a
            // source slot before reading it when the target starts at or below the source.
            unsafe { target.add(index).write_volatile(source.add(index).read()) };
        }
    } else {
        for index in (0..count).rev() {
            // SAFETY: as above; a backward copy is safe when the target starts above.
            unsafe { target.add(index).write_volatile(source.add(index).read()) };
        }
    }
    Ctl::Next
}

fn local_message(name: Value) -> String {
    let name = Gc::<Str>::downcast(name).expect("code variable names are strings");
    format!(
        "cannot access local variable '{}' where it is not associated with a value",
        *name
    )
}

fn js_tdz(rt: &mut Rt, name: Value) -> objects::Raised {
    let name = Gc::<Str>::exact(name).expect("code variable name");
    crate::js_runtime::throw(
        rt, &crate::js_runtime::JS_REFERENCE_ERROR_TYPE, Exc::NameError,
        format_args!("Cannot access '{}' before initialization", *name),
    )
}

/// Raises the name-aware error for an unbound local slot.
///
/// # Safety
/// The running frame is published and `slot` is a fixed local slot.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn local_error(th: *mut Thread, slot: usize) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { Rt::from_thread(th) };
    // SAFETY: the published frame has an exact function.
    let function = unsafe { frame_function(header(rt.th.base, FUNC_SLOT)) };
    let code = function.code();
    let name = code.slot_name(slot);
    if code.has_flags(compiler::CodeFlags::JS) {
        return to_abi(Err(js_tdz(rt, name)));
    }
    let message = local_message(name);
    to_abi(Err(rt.raise(Exc::UnboundLocalError, message)))
}

/// Raises the local- or free-variable error for an empty cell.
///
/// # Safety
/// The running frame is published and `index` is a verified U operand.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn cell_error(th: *mut Thread, index: usize) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { Rt::from_thread(th) };
    // SAFETY: the published frame has an exact function.
    let function = unsafe { frame_function(header(rt.th.base, FUNC_SLOT)) };
    let code = function.code();
    // SAFETY: index is a verified U operand of the published instruction.
    let descriptor = unsafe { *code.cells().get_unchecked(index) };
    let name = code.name_at(descriptor.name);
    if code.has_flags(compiler::CodeFlags::JS) {
        return to_abi(Err(js_tdz(rt, name)));
    }
    let (exception, message) = match descriptor.source {
        CellSource::Slot(_) | CellSource::LazySlot(_) => (Exc::UnboundLocalError, local_message(name)),
        CellSource::Closure(_) | CellSource::Value(_) => {
            let name = Gc::<Str>::downcast(name).expect("code variable names are strings");
            (
                Exc::NameError,
                format!(
                    "cannot access free variable '{}' where it is not associated with a value in enclosing scope",
                    *name
                ),
            )
        }
    };
    to_abi(Err(rt.raise(exception, message)))
}
