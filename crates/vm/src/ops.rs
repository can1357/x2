//! Handler bodies: one per opcode, the only place opcode semantics live (codegen.md Part 1).
//! [`crate::dispatch`] wraps every body named here into the threaded handlers, the
//! step-reenter handlers, the `match` driver and the `WIDE` path.
//!
//! # Writing a body
//!
//! ```text
//! #[inline(always)]
//! pub unsafe fn NAME(st: &mut St, o: impl Operands) -> Ctl
//! ```
//!
//! - **Operands** come from `o` (`o.a()`, `o.b()`, `o.c()`, `o.d()`, `o.sd()`), never from
//!   `st.a()` and friends: the same body runs with 8/16-bit operands and, under a `WIDE`
//!   prefix, with 16/32-bit ones ([`crate::operand`]). X words come from `st.fetch()`
//!   (call it before any jump: displacements count from the next instruction).
//! - **Registers and constants**: `st.r(i)`, `st.w(i, v)`, `st.k(i)`. The verifier checked
//!   every operand (H3); handlers never re-check. Read all inputs before writing any output
//!   (H1) and write outputs only on success (H2).
//! - **Anything that can allocate, raise or run Python** goes through
//!   `slow!(st, o, path::helper(st.th, …))` ([`crate::slow`], D2/D3). It yields the result
//!   `Value` and makes the body return `Ctl::Raise` on `ERR`. `slow_opt!` is the variant
//!   for helpers that report a miss as `MISSING`. Nothing else may call into `objects`.
//! - **Conditional jumps**: `branch!(st, o, displacement)` on the taken side (D4 barrier, the
//!   jump, the D5 poll when backwards). **Unconditional backward jumps**: `poll!(st, o)`
//!   after the jump.
//! - **Calls and returns** change `st.base`, `st.kbase` and `st.pc` and return `Ctl::Next`:
//!   call handlers use [`crate::call::call_from_frame`], [`crate::call::call_method_from_frame`]
//!   and [`crate::call::call_ex_from_frame`] (which push frames with
//!   [`crate::frame::enter_py`], counting the recursion depth), returns use
//!   [`crate::frame::return_from`]. Generator frames: [`crate::generator`] (`SEND` uses
//!   `resume_from_send`, `YIELD` uses `suspend`). `RERAISE` returns
//!   [`crate::unwind::reraise`].
//! - **Caches**: `crate::code::{attr_site, global_site, call_site, item_site, iter_site}`
//!   give a site record from `KBASE`; its immutable part (name, keyword names, site kind) is
//!   what the canonical opcodes use.
//! - **D7**: nothing survives in locals across instructions; a body that needs state later
//!   keeps it in a frame slot or a heap object.
//!
//! How four typical bodies read:
//!
//! ```text
//! /// `LOAD_ATTR A, B, C`: `R[A] = getattr(R[B], attr[C])`.
//! pub unsafe fn LOAD_ATTR(st: &mut St, o: impl Operands) -> Ctl {
//!     // SAFETY: verified operands (H3).
//!     let (object, name) = unsafe { (st.r(o.b()), (*attr_site(st, o.c())).name) };
//!     let value = slow!(st, o, access::load_attr(st.th, object, name));
//!     // SAFETY: A is a register (H2: written only on success).
//!     unsafe { st.w(o.a(), value) };
//!     Ctl::Next
//! }
//!
//! /// `BR_CMP_VK A, B, C + X:J`: compare `R[A]` with `K[B]`, jump by X when taken.
//! pub unsafe fn BR_CMP_VK(st: &mut St, o: impl Operands) -> Ctl {
//!     // SAFETY: verified operands; the X word exists.
//!     let (x, y, jump) = unsafe { (st.r(o.a()), st.k(o.b()), st.fetch().x_displacement()) };
//!     let flags = cmp_flags(o.c());                      // CmpFlags, verified byte
//!     let taken = match fast_ordering(x, y) {            // INT×INT or FLOAT×FLOAT, no switch on the id
//!         Some(ordering) if flags.op().is_ordering() => flags.taken(ordering),
//!         _ => flags.branches_on(slow!(st, o, compare::compare_truth(st.th, x, y, flags.to_u8().into())) == Value::TRUE),
//!     };
//!     if taken {
//!         branch!(st, o, jump);
//!     }
//!     Ctl::Next
//! }
//!
//! /// `CALL A, B, C + X:I_CALL`: call `R[B-2]` with `R[B .. B+C]`, result to `R[A]`.
//! pub unsafe fn CALL(st: &mut St, o: impl Operands) -> Ctl {
//!     // SAFETY: the X word exists; fetch it first, the callee returns past it.
//!     let _site = unsafe { st.fetch() };
//!     // SAFETY: verified call window (F2).
//!     unsafe { call_from_frame(st, o, o.a(), o.b(), o.c(), Value::NONE) }
//! }
//!
//! /// `BUILD_LIST A, B, C`: `R[A]` = list of `R[B .. B+C]`.
//! pub unsafe fn BUILD_LIST(st: &mut St, o: impl Operands) -> Ctl {
//!     let items = st.base.wrapping_add(o.b());          // stack slots never move
//!     let list = slow!(st, o, data::build_list(st.th, items, o.c()));
//!     // SAFETY: A is a register.
//!     unsafe { st.w(o.a(), list) };
//!     Ctl::Next
//! }
//! // data.rs
//! #[cold]
//! #[inline(never)]
//! pub unsafe extern "C" fn build_list(th: *mut Thread, items: *const Value, count: usize) -> u64 {
//!     // SAFETY: running thread; `items` is a window of the published frame, rooted by it.
//!     let (rt, items) = unsafe { (Rt::from_thread(th), slice::from_raw_parts(items, count)) };
//!     to_abi(list::from_slice(rt, items))
//! }
//! ```
//!
//! # Safety contract of every body
//!
//! `st` is the state of a driver running verified code at an instruction boundary: `st.pc`
//! is just past the core word (`WIDE` included), `st.base` is a live frame whose header and
//! `framesize` slots exist, `st.kbase` is its code's `K[0]`, `st.th` is the running thread,
//! and `o` decodes the current instruction.
//!
//! # Routing: how handler packages land
//!
//! The drivers need a body named after every opcode in this module. Each handler package
//! owns its own files under `src/ops/` and lists the bodies it provides in a `pub use` below.
//! Every opcode whose package has not landed yet is listed in the `missing!` invocation
//! instead, which generates a body that raises
//! `SystemError: x2: opcode NAME has no handler yet (its handler package has not landed)`.
//! When a package lands, its integrator adds `mod <file>;` and the `pub use` line, and
//! deletes exactly those names from the `missing!` list. An opcode named in both places, or
//! in neither, is a compile error, so the crate builds at every stage and never routes an
//! opcode silently.

#![allow(
    clippy::needless_pass_by_ref_mut,
    reason = "every body has the uniform signature the drivers call, whether or not it moves control"
)]

mod access;
mod arith;
mod attrs_cached;
mod calls;
mod control;
mod coro;
mod data;
mod exceptions;
mod globals_cached;
mod items_cached;
mod iter_cached;
mod moves;
mod patterns;

use abi::{Ctl, Op, St};

pub use access::{
    DEL_ITEM, DELETE_ATTR, DELETE_GLOBAL, DELETE_NAME, GET_ITEM, GET_ITEM_K, GET_ITER, IMPORT_FROM,
    IMPORT_NAME, IMPORT_STAR, ITER_NEXT, LOAD_ATTR, LOAD_FROM_DICT_OR_DEREF,
    LOAD_FROM_DICT_OR_GLOBALS, LOAD_GLOBAL, LOAD_LOCALS, LOAD_METHOD, LOAD_NAME, SET_ITEM,
    SET_ITEM_K, STORE_ATTR, STORE_GLOBAL, STORE_NAME,
};
pub use arith::{
    ADDKV, ADDVK, ADDVV, ANDKV, ANDVK, ANDVV, FLOORDIVKV, FLOORDIVVK, FLOORDIVVV, IADDVK, IADDVV,
    IANDVK, IANDVV, IFLOORDIVVK, IFLOORDIVVV, ILSHIFTVK, ILSHIFTVV, IMATMULVK, IMATMULVV, IMODVK,
    IMODVV, IMULVK, IMULVV, IORVK, IORVV, IPOWVK, IPOWVV, IRSHIFTVK, IRSHIFTVV, ISUBVK, ISUBVV,
    ITRUEDIVVK, ITRUEDIVVV, IXORVK, IXORVV, LSHIFTKV, LSHIFTVK, LSHIFTVV, MATMULKV, MATMULVK,
    MATMULVV, MODKV, MODVK, MODVV, MULKV, MULVK, MULVV, ORKV, ORVK, ORVV, POWKV, POWVK, POWVV,
    RSHIFTKV, RSHIFTVK, RSHIFTVV, SUBKV, SUBVK, SUBVV, TRUEDIVKV, TRUEDIVVK, TRUEDIVVV, XORKV,
    XORVK, XORVV,
};
pub use calls::{
    CALL, CALL_EX, CALL_KW, CALL_METHOD, CALL_METHOD_PY_EXACT, CALL_NATIVE, CALL_PY_EXACT,
    CELL_REF, DICT_MERGE, LOAD_BUILD_CLASS, MAKE_CELL, MAKE_FUNCTION,
};
pub use control::{BR_FALSE, BR_TRUE, ENTER, JMP, RETURN, RETURN_NONE, WIDE};
pub use coro::{
    AITER_NEXT, ASYNC_WITH_ENTER, ASYNC_WITH_EXIT, GET_AITER, GET_AWAITABLE, RESUME, SEND, YIELD,
};
pub use data::{
    BOOL, BR_CMP_VK, BR_CMP_VV, BUILD_DICT, BUILD_LIST, BUILD_SET, BUILD_SLICE, BUILD_STR,
    BUILD_TUPLE, CMP_EQ, CMP_GE, CMP_GT, CMP_IN, CMP_IS, CMP_IS_NOT, CMP_LE, CMP_LT, CMP_NE,
    CMP_NOT_IN, COPY_RANGE, DELETE_CELL, DELETE_LOCAL, DICT_SET, DICT_UPDATE, FORMAT_VALUE, INVERT,
    LIST_APPEND, LIST_EXTEND, LOAD_CELL, LOAD_COMMON_CONST, LOAD_LOCAL, NEG, NOT, POS, SET_ADD,
    SET_UPDATE, STORE_CELL, UNPACK, UNPACK_EX,
};
pub use exceptions::{
    ASSERT_FAIL, EXC_ENTER, EXC_GROUP_MERGE, EXC_GROUP_SPLIT, EXC_LEAVE, EXC_MATCH, RAISE, RERAISE,
    WITH_ENTER, WITH_EXIT,
};
pub use attrs_cached::{
    LOAD_ATTR_CLASS, LOAD_ATTR_DICT, LOAD_ATTR_MODULE, LOAD_ATTR_SLOT, LOAD_METHOD_FUNC,
    STORE_ATTR_DICT, STORE_ATTR_SLOT,
};
pub use globals_cached::LOAD_GLOBAL_CACHED;
pub use items_cached::{GET_ITEM_DICT, GET_ITEM_LIST_INT, GET_ITEM_TUPLE_INT};
pub use iter_cached::{ITER_NEXT_LIST, ITER_NEXT_RANGE, ITER_NEXT_TUPLE};
pub use moves::{CLEAR, LOAD_BOOL, LOAD_CONST, LOAD_NONE, LOAD_SMALLINT, MOVE, NOP};
pub use patterns::{
    BUILD_INTERPOLATION, BUILD_TEMPLATE, GET_LEN, MATCH_CLASS, MATCH_KEYS, MATCH_MAPPING,
    MATCH_SEQUENCE,
};

use crate::operand::Operands;
use crate::slow::{no_handler, slow};

/// Generates a body for each opcode whose handler package has not landed (see the module
/// docs).
macro_rules! missing {
    ($($name:ident)*) => {$(
        #[doc = concat!("`", stringify!($name), "`: its handler package has not landed; raises `SystemError`.")]
        ///
        /// # Safety
        /// Handler-body contract.
        #[expect(non_snake_case, reason = "handler bodies are named after their opcodes")]
        pub unsafe fn $name(st: &mut St, o: impl Operands) -> Ctl {
            let _ = slow!(st, o, no_handler(st.th, u32::from(Op::$name as u8)));
            Ctl::Raise
        }
    )*};
}

missing! {
    // Locals, cells, functions.
    // Names and globals.
    // Attributes and items.
    // Unary operators and comparisons.
    // Branches and iteration.
    // Generators and coroutines.
    // Exceptions and `with`.
    // Containers, unpacking, strings.
    // Imports, assertions, patterns.
    // Calls.
    // Arithmetic (the family body is `arith::arith`; `` has landed).
    // Quickened forms (Phase 6); never emitted by the compiler.
}
