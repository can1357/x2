//! Data operations: locals, closure cells, scalar operations and container windows.
#![expect(
    non_snake_case,
    reason = "handler bodies are named after their opcodes"
)]

use abi::{CommonConst, Ctl, FUNC_SLOT, St, Thread, Value};
use compiler::CellSource;
use objects::string::Str;
use objects::tuple::{self, Tuple};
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
    BUILD_DICT, BUILD_LIST, BUILD_SET, BUILD_SLICE, BUILD_STR, BUILD_TUPLE, DICT_SET, DICT_UPDATE,
    FORMAT_VALUE, LIST_APPEND, LIST_EXTEND, SET_ADD, SET_UPDATE,
};
pub use scalar::{
    BOOL, BR_CMP_VK, BR_CMP_VV, CMP_EQ, CMP_GE, CMP_GT, CMP_IN, CMP_IS, CMP_IS_NOT, CMP_LE, CMP_LT,
    CMP_NE, CMP_NOT_IN, INVERT, NEG, NOT, POS,
};
pub use unpack::{UNPACK, UNPACK_EX};

/// The liveness test of the `BUILD_SLICE` fusion, for other fused steps (`ITER_NEXT` with its
/// `UNPACK`).
pub use containers::temporary_dead_after;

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

/// Resolves a cell from its local slot or the running function's closure tuple.
///
/// # Safety
/// Handler-body contract; `index` is a verified cell descriptor index.
#[inline(always)]
unsafe fn resolve_cell(st: &St, index: usize) -> Gc<ClosureCell> {
    // SAFETY: the K block and cell index belong to the verified running code.
    let code = unsafe { running_code(st) };
    // SAFETY: index is a verified U operand (H3).
    let source = unsafe { code.cells().get_unchecked(index) }.source;
    // Unchecked unwraps: a panic branch would give every cell handler a stack frame.
    let value = match source {
        // SAFETY: the descriptor's local slot contains its MAKE_CELL result.
        CellSource::Slot(slot) => unsafe { st.r(slot as usize) },
        CellSource::Closure(index) => {
            // SAFETY: every running frame has an exact function in its header, whose closure
            // is a tuple holding one cell per free-variable descriptor of its code.
            unsafe {
                let function = frame_function(header(st.base, FUNC_SLOT));
                let closure = Gc::<Tuple>::exact(function.closure()).unwrap_unchecked();
                tuple::item_at(closure, index as usize).unwrap_unchecked()
            }
        }
    };
    // SAFETY: both sources hold a cell for a verified descriptor (see above).
    unsafe { Gc::<ClosureCell>::downcast(value).unwrap_unchecked() }
}

/// `LOAD_CELL A, D`: reads a local cell or a free variable.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn LOAD_CELL(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: D is a verified U operand.
    let value = unsafe { resolve_cell(st, o.d()) }.get();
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
    let (cell, value) = unsafe { (resolve_cell(st, o.a()), st.r(o.d())) };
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
    let cell = unsafe { resolve_cell(st, o.a()) };
    if cell.is_empty() {
        let _ = slow!(st, o, cell_error(st.th, o.a()));
        return Ctl::Raise;
    }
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
    let message = local_message(function.code().slot_name(slot));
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
    let (exception, message) = match descriptor.source {
        CellSource::Slot(_) => (Exc::UnboundLocalError, local_message(name)),
        CellSource::Closure(_) => {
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
