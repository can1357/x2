//! Container display windows, comprehension mutation and f-string operations.
#![expect(
    non_snake_case,
    reason = "handler bodies are named after their opcodes"
)]

use core::hint::cold_path;
use core::slice as raw_slice;

use abi::{
    Access, Ctl, FUNC_SLOT, GcHeader, Ins, Kind, ObjKind, Op, Operands as Layout, Role, St,
    Thread, Value,
};
use compiler::opflags::{CONVERSION_NONE, FORMAT_HAS_SPEC, YIELD_DELEGATED};
use compiler::CodeFlags;
use objects::dict::{self, Dict, FrozenDict};
use objects::list::{self, List};
use objects::set::{self, Set};
use objects::{
    BuiltinType, Exc, Gc, Rt, Slot, copy_values, format, slice, to_abi, tuple, unit_to_abi,
};

use super::super::items_cached::watched_store;
use crate::code::{Code, item_site, running_code};
use crate::frame::header;
use crate::function::frame_function;
use crate::operand::{Narrow, Operands};
use crate::slow::{generic, slow};

/// Borrows a verified input window of the published frame, which roots every element.
///
/// # Safety
/// `items` points to `count` readable slots in that frame.
const unsafe fn values<'a>(items: *const Value, count: usize) -> &'a [Value] {
    // SAFETY: caller contract; stack mappings and slots never move.
    unsafe { raw_slice::from_raw_parts(items, count) }
}

macro_rules! builders {
    ($(($name:ident, $helper:ident)),* $(,)?) => {$(
        #[doc = concat!("`", stringify!($name), " A, B, C`: builds from the verified input window.")]
        ///
        /// # Safety
        /// Handler-body contract.
        #[inline(always)]
        pub unsafe fn $name(st: &mut St, o: impl Operands) -> Ctl {
            let items = st.base.wrapping_add(o.b());
            let result = slow!(st, o, $helper(st.th, items, o.c()));
            // SAFETY: A is verified and construction succeeded (H2).
            unsafe { st.w(o.a(), result) };
            Ctl::Next
        }
    )*};
}
builders! {
    (BUILD_SET, build_set), (BUILD_DICT, build_dict),
}

/// Non-collecting grant-only inline list construction for `1..=INLINE_MAX` items.
///
/// # Safety
/// `th` is the running thread, and `items` points to `count` readable stack slots.
#[inline(never)]
unsafe fn try_build_list_nonempty(
    th: *mut Thread,
    items: *const Value,
    count: usize,
) -> Option<Value> {
    let fresh = list::fresh_layout(count)?;
    // SAFETY: caller contract; `try_alloc_granted` never collects, re-enters or raises.
    let rt = unsafe { Rt::from_thread(th) };
    let ty = rt.ty(BuiltinType::List);
    let header = rt
        .heap_mut()
        .try_alloc_granted(ObjKind::List, ty.as_ptr().cast(), fresh.size)?;
    let object = header.as_ptr().cast::<u8>();
    // SAFETY: the freshly granted inline list has room for `fresh.words` and `count` items;
    // it is young (no write barrier) and the verified source window is disjoint.
    unsafe {
        let body = object.add(GcHeader::SIZE).cast::<u64>();
        for (index, &word) in fresh.words.iter().enumerate() {
            let at = body.add(index);
            if fresh.items_word == Some(index) {
                at.cast::<*mut Value>()
                    .write(object.add(word as usize).cast());
            } else {
                at.write(word);
            }
        }
        copy_values(items, object.add(fresh.items_offset).cast(), count);
    }
    Some(Value::heap(Kind::List, header.as_ptr()))
}

/// `BUILD_LIST A, B, C`: builds an exact list from the verified input window, using the
/// non-collecting size-class grant when possible.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn BUILD_LIST(st: &mut St, o: impl Operands) -> Ctl {
    let items = st.base.wrapping_add(o.b());
    let count = o.c();
    let hit = if count == 0 {
        // SAFETY: `st.th` is the running runtime; `try_alloc_granted` zero-initializes all
        // `size_of::<List>()` bytes (matching `list::new_empty`) and never collects.
        let rt = unsafe { Rt::from_thread(st.th) };
        let ty = rt.ty(BuiltinType::List);
        rt.heap_mut()
            .try_alloc_granted(ObjKind::List, ty.as_ptr().cast(), size_of::<List>())
            .map(|header| Value::heap(Kind::List, header.as_ptr()))
    } else {
        // SAFETY: verified input window in the live frame.
        unsafe { try_build_list_nonempty(st.th, items, count) }
    };
    let result = if let Some(value) = hit {
        value
    } else {
        slow!(st, o, build_list(st.th, items, count))
    };
    // SAFETY: A is verified and construction succeeded (H2).
    unsafe { st.w(o.a(), result) };
    Ctl::Next
}

/// `BUILD_TUPLE A, B, C`: builds an exact tuple from the verified input window, canonicalizing
/// the empty tuple and using the non-collecting size-class grant for small tuples.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn BUILD_TUPLE(st: &mut St, o: impl Operands) -> Ctl {
    let items = st.base.wrapping_add(o.b());
    let count = o.c();
    let hit = if count == 0 {
        // SAFETY: `st.th` is the running runtime; reading the canonical empty tuple never collects.
        Some(unsafe { Rt::from_thread_ref(st.th) }.shared().consts.empty_tuple)
    } else {
        // SAFETY: verified stack window; `try_from_slice` never collects and the slice borrow
        // ends before `slow!`.
        unsafe { tuple::try_from_slice(Rt::from_thread(st.th), values(items, count)) }
    };
    let result = if let Some(value) = hit {
        value
    } else {
        slow!(st, o, build_tuple(st.th, items, count))
    };
    // SAFETY: A is verified and construction succeeded (H2).
    unsafe { st.w(o.a(), result) };
    Ctl::Next
}

/// `BUILD_DICT_SHAPE A, B, C + X:K`: instantiate the literal layout with C fresh field values.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn BUILD_DICT_SHAPE(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: X indexes the verified constant pool.
    let template = unsafe {
        let index = st.fetch().bits() as usize;
        st.k(index)
    };
    let items = st.base.wrapping_add(o.b());
    let count = o.c();
    // Use the driver's active base, not the thread's last published frame. The explicit
    // slice borrow ends before slow!: only the grant-only constructor may see this slice.
    let hit = Gc::<FrozenDict>::downcast(template).and_then(|shape| {
        // SAFETY: verified window in the separate VM stack mapping. No collection, root
        // scan, callback or register write can occur during this borrow.
        unsafe {
            dict::try_from_literal_template(
                Rt::from_thread(st.th),
                shape,
                core::slice::from_raw_parts(items, count),
            )
        }
    });
    let result = if let Some(value) = hit {
        value
    } else {
        slow!(st, o, build_dict_shape(st.th, template, items, count))
    };
    // SAFETY: A is a verified destination, written only after construction succeeds.
    unsafe { st.w(o.a(), result) };
    Ctl::Next
}

/// # Safety
/// The published frame roots `template` and the `count` readable slots at `items`.
#[cold]
#[inline(never)]
unsafe extern "C" fn build_dict_shape(
    th: *mut Thread,
    template: Value,
    items: *const Value,
    count: usize,
) -> u64 {
    // SAFETY: slow! published the running thread.
    let rt = unsafe { Rt::from_thread(th) };
    // SAFETY: frame mappings never move; the published frame roots the input through
    // allocation. The constructor reads the raw slots after GC, without a live slice borrow.
    to_abi(unsafe { dict::from_literal_descriptor_window(rt, template, items, count) })
}

/// `BUILD_SLICE A, B, C`: `R[A] = slice(R[B], R[B+1][, R[B+2]])`.
///
/// A narrow subscript on an exact list, or a read from exact bytes, can run without allocating
/// the slice if `R[A]` is dead after the subscript (see [`key_dead`]). Errors are raised at
/// the subscript, as without fusion.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn BUILD_SLICE<O: Operands>(st: &mut St, o: O) -> Ctl {
    if !O::WIDE {
        // The fused step runs Rust code that can raise: the generic variant only (D8).
        generic!(st, o);
        // SAFETY: handler-body contract; the verifier guarantees an instruction follows.
        if let Some(target) = unsafe { fusion(st, o.a()) } {
            // Continue as the subscript: its core word, then its X word; it publishes its
            // own PC, so errors and tracebacks point at it.
            // SAFETY: both words exist (verified code).
            let fused = unsafe {
                st.ins = st.fetch();
                let fused = Narrow::of(st);
                let _ = st.fetch();
                fused
            };
            let (parts, count) = (st.base.wrapping_add(o.b()), o.c());
            let result = match target {
                SliceTarget::List(list, true) => {
                    // SAFETY: A is the subscript's verified value register.
                    let value = unsafe { st.r(fused.a()) };
                    let _ = slow!(st, fused, list_set_slice(st.th, list, parts, count, value));
                    return Ctl::Next;
                }
                SliceTarget::List(list, false) => {
                    slow!(st, fused, list_get_slice(st.th, list, parts, count))
                }
                SliceTarget::Bytes(bytes) => {
                    slow!(st, fused, bytes_get_slice(st.th, bytes, parts, count))
                }
            };
            // SAFETY: A is the subscript's verified destination; it succeeded (H2).
            unsafe { st.w(fused.a(), result) };
            return Ctl::Next;
        }
    }
    let items = st.base.wrapping_add(o.b());
    let result = slow!(st, o, build_slice(st.th, items, o.c()));
    // SAFETY: A is verified and construction succeeded (H2).
    unsafe { st.w(o.a(), result) };
    Ctl::Next
}

/// [`crate::code::ItemCache::aux`] of a subscript right after a narrow `BUILD_SLICE` keyed by
/// it: not yet decided whether the slice register is dead after the subscript.
const FUSION_UNKNOWN: u32 = 0;
/// [`crate::code::ItemCache::aux`]: the slice register is dead after the subscript
/// ([`key_dead`]).
const FUSION_DEAD: u32 = 1;
/// [`crate::code::ItemCache::aux`]: the slice register may be read after the subscript.
const FUSION_LIVE: u32 = 2;

enum SliceTarget {
    List(Gc<List>, bool),
    Bytes(Value),
}

/// Whether the narrow `BUILD_SLICE` into `R[key]` whose core word was just fetched fuses with
/// the next instruction (see [`BUILD_SLICE`]). Reads only, apart from memoising the code-only part of the
/// decision ([`key_dead`]) in the subscript's site, which the subscript itself never uses.
///
/// # Safety
/// `st` is a running handler's state just past a narrow `BUILD_SLICE` core word.
#[inline(always)]
unsafe fn fusion(st: &St, key: usize) -> Option<SliceTarget> {
    // SAFETY: a BUILD_SLICE is never the last word of verified code.
    let next = unsafe { *st.pc };
    let store = if next.op_byte() == Op::GET_ITEM as u8 {
        false
    } else if next.op_byte() == Op::SET_ITEM as u8 {
        true
    } else {
        return None;
    };
    // The slice must be the key only: the fused step never writes it, so the subscript may
    // not read it as the container or the stored value.
    if next.c() != key || next.b() == key || (store && next.a() == key) {
        return None;
    }
    // SAFETY: the next instruction's B is a verified register.
    let value = unsafe { st.r(next.b()) };
    let target = if let Some(list) = Gc::<List>::exact(value) {
        SliceTarget::List(list, store)
    } else if !store && Gc::<objects::bytes::Bytes>::downcast(value).is_some() {
        // SAFETY: st.th is the running thread; the type check cannot collect.
        let rt = unsafe { Rt::from_thread(st.th) };
        if !rt.is_exact(value, objects::BuiltinType::Bytes) {
            return None;
        }
        SliceTarget::Bytes(value)
    } else {
        return None;
    };
    // SAFETY: the subscript's verified X word follows its core word and indexes this code's
    // item sites; the record lives as long as the code.
    let site = unsafe { item_site(st, (*st.pc.add(1)).bits() as usize) };
    // SAFETY: as above; nothing else holds a reference into the record.
    let verdict = unsafe { (*site).aux };
    let dead = if verdict == FUSION_UNKNOWN {
        // SAFETY: caller contract.
        let dead = unsafe { key_dead(st, key, next, store) };
        // SAFETY: as above.
        unsafe { (*site).aux = if dead { FUSION_DEAD } else { FUSION_LIVE } };
        dead
    } else {
        verdict == FUSION_DEAD
    };
    dead.then_some(target)
}

/// Whether the slice register `R[key]` of a narrow `BUILD_SLICE` is an unobservable temporary
/// once the subscript `next` after it has run: on the subscript's exception edge it is above
/// the handler's live top, and on its fall-through it is above the next instruction's live
/// top, overwritten by the subscript itself (`GET_ITEM` with `A == key`), or written by the
/// next instruction without being read (`LOAD_*`/`MOVE` into it; live tops count every
/// register an instruction writes, so the first test alone misses these). A named local is
/// never fused: frame objects can read it at any time. Depends only on the code.
///
/// # Safety
/// As [`fusion`]; `next` is the subscript's core word.
#[cold]
#[inline(never)]
unsafe fn key_dead(st: &St, key: usize, next: Ins, store: bool) -> bool {
    // SAFETY: the running frame's code; the subscript is two words (core and X), and an
    // instruction follows it in verified code.
    unsafe {
        temporary_dead_after(
            running_code(st),
            key,
            st.pc,
            st.pc.add(2),
            !store && next.a() == key,
        )
    }
}

/// Whether `R[register]` is an unobservable temporary once the instruction starting at `at`
/// has run and fallen through to the instruction starting at `after`, so a fused step may
/// leave a value it would have held unwritten.
///
/// Holds when `register` is not a named local (frame objects read those at any time); on
/// `at`'s exception edge it is above the handler's live top; and on the fall-through the
/// instruction at `at` overwrites it (`overwritten`, the caller's knowledge of its operands)
/// or every path from `after` writes it before reading it ([`written_before_read`]). Live
/// tops alone cannot tell: they count every register below the highest live one, so a temp
/// below another live temp always looks live. Depends only on the code: callers may memoise
/// it per instruction.
///
/// # Safety
/// `at` and `after` are instruction starts in `code`'s execution copy, `after` the one that
/// follows `at`.
pub unsafe fn temporary_dead_after(
    code: Gc<Code>,
    register: usize,
    at: *const Ins,
    after: *const Ins,
    overwritten: bool,
) -> bool {
    if register < code.nlocals() {
        return false;
    }
    // SAFETY: both are instruction starts of this execution copy (caller contract).
    let (at_pc, after_pc) = unsafe { (code.pc_of(at), code.pc_of(after)) };
    let handled = code
        .handler_at(at_pc)
        .is_none_or(|entry| register >= code.live_top(entry.target));
    handled && (overwritten || written_before_read(code, register, after_pc))
}

/// Instructions [`written_before_read`] examines before it gives up (answers "live"): enough
/// for a loop body's exhaustion path to come round an enclosing loop of a hundred-odd
/// instructions (`for k, v in d.items()` inside a larger loop) to the next write.
const SCAN_BUDGET: usize = 512;

/// Opcodes whose operand roles do not tell every register they read or write, or whose
/// control flow the scan does not model: [`written_before_read`] answers "live" on them.
const UNMODELLED: [Op; 10] = [
    Op::WIDE,
    Op::WIDE32,
    Op::ENTER,
    Op::DICT_MERGE,
    Op::SEND,
    Op::AITER_NEXT,
    Op::IMPORT_FROM,
    Op::MAKE_FUNCTION,
    Op::RAISE,
    Op::RERAISE,
];

/// Whether every path from the instruction at word `start` writes `R[register]` before
/// reading it, or reaches a point where it is above the live top (dead by the live-top
/// invariant), without the unwinder reading it either.
///
/// A bounded forward scan of the canonical code: each instruction's register operands come
/// from its opcode's roles; `JMP`, the conditional branches and `ITER_NEXT` (which writes its
/// item only on the jump into the loop body) are followed; `RETURN`/`RETURN_NONE` end a
/// path. Window operands, the [`UNMODELLED`] opcodes, a handler covering a scanned
/// instruction whose target may read the register, or more than [`SCAN_BUDGET`]
/// instructions answer "live". Conservative: false never makes a fusion unsound.
fn written_before_read(code: Gc<Code>, register: usize, start: u32) -> bool {
    let canon = code.canon();
    let mut pending = vec![start];
    let mut seen = vec![false; canon.len()];
    let mut scanned = 0;
    while let Some(pc) = pending.pop() {
        match seen.get_mut(pc as usize) {
            Some(true) => continue,
            Some(visited) => *visited = true,
            None => return false,
        }
        if scanned == SCAN_BUDGET {
            return false;
        }
        scanned += 1;
        if register >= code.live_top(pc) {
            continue;
        }
        let Some(&ins) = canon.get(pc as usize) else {
            return false;
        };
        let Some(op) = ins.op() else {
            return false;
        };
        // A plain `YIELD` reads its value, writes the sent one and resumes at the next
        // instruction (the frame's temporaries are invisible while it is suspended); a
        // delegated one resumes at its `SEND`, which the scan does not model.
        if UNMODELLED.contains(&op)
            || (op == Op::YIELD && ins.c() == YIELD_DELEGATED as usize)
            || code
                .handler_at(pc)
                .is_some_and(|entry| register < code.live_top(entry.target))
        {
            return false;
        }
        let fields = match op.operands_for_c(ins.c() as u32) {
            Layout::Abc { a, b, c } => [(a, ins.a()), (b, ins.b()), (c, ins.c())],
            Layout::Ad { a, d } => [(a, ins.a()), (d, ins.d()), (Role::Unused, 0)],
        };
        let mut writes = false;
        for (role, value) in fields {
            match role {
                Role::Reg(Access::Write) if value == register => writes = true,
                Role::Reg(Access::Read | Access::ReadWrite) if value == register => return false,
                Role::Window(..) => return false,
                _ => {}
            }
        }
        let next = pc + 1 + op.x_words() as u32;
        let target = |displacement: isize| next.checked_add_signed(displacement as i32);
        let canonical = op.canonical();
        if canonical == Op::RETURN || canonical == Op::RETURN_NONE {
            continue;
        }
        if canonical == Op::ITER_NEXT {
            // The item is written only on the jump into the loop body; exhaustion falls
            // through without writing it.
            let Some(body) = canon
                .get(pc as usize + 1)
                .and_then(|x| target(x.x_displacement()))
            else {
                return false;
            };
            if !writes {
                pending.push(body);
            }
            pending.push(next);
            continue;
        }
        if writes {
            continue;
        }
        let info = op.info();
        let d_jump = matches!(info.operands, Layout::Ad { d: Role::Jump, .. });
        if d_jump {
            let Some(jumped) = target(ins.sd()) else {
                return false;
            };
            pending.push(jumped);
            if canonical != Op::JMP {
                pending.push(next);
            }
        } else if info.x == Some(Role::Jump) {
            let Some(jumped) = canon
                .get(pc as usize + 1)
                .and_then(|x| target(x.x_displacement()))
            else {
                return false;
            };
            pending.push(jumped);
            pending.push(next);
        } else {
            pending.push(next);
        }
    }
    true
}

/// The parts of a `BUILD_SLICE` window: start, stop and step (`None` when C is 2).
///
/// # Safety
/// `parts` points at `count` (2 or 3) rooted slots.
const unsafe fn slice_parts(parts: *const Value, count: usize) -> (Value, Value, Value) {
    // SAFETY: caller contract.
    let parts = unsafe { values(parts, count) };
    (
        parts[0],
        parts[1],
        if count == 3 { parts[2] } else { Value::NONE },
    )
}

/// `list[start:stop:step]` of an exact list from a slice window (fused `BUILD_SLICE`).
///
/// # Safety
/// As `build_list`; `list` is rooted by its register.
#[cold]
#[inline(never)]
unsafe extern "C" fn list_get_slice(
    th: *mut Thread,
    list: Gc<List>,
    parts: *const Value,
    count: usize,
) -> u64 {
    // SAFETY: caller contract; the parts are read before anything allocates.
    let (rt, (start, stop, step)) = unsafe { (Rt::from_thread(th), slice_parts(parts, count)) };
    to_abi(list::get_slice(rt, list, start, stop, step))
}

/// Reads a slice of exact `bytes` from a fused slice window.
///
/// # Safety
/// As [`list_get_slice`]; `bytes` is rooted by its register.
#[cold]
#[inline(never)]
unsafe extern "C" fn bytes_get_slice(
    th: *mut Thread,
    bytes: Value,
    parts: *const Value,
    count: usize,
) -> u64 {
    // SAFETY: caller contract; the parts are read before anything allocates.
    let (rt, (start, stop, step)) = unsafe { (Rt::from_thread(th), slice_parts(parts, count)) };
    to_abi(objects::bytes::get_slice(rt, bytes, start, stop, step))
}

/// `list[start:stop:step] = value` of an exact list from a slice window (fused
/// `BUILD_SLICE`).
///
/// # Safety
/// As [`list_get_slice`]; `value` is rooted by its register.
#[cold]
#[inline(never)]
unsafe extern "C" fn list_set_slice(
    th: *mut Thread,
    list: Gc<List>,
    parts: *const Value,
    count: usize,
    value: Value,
) -> u64 {
    // SAFETY: caller contract.
    let (rt, (start, stop, step)) = unsafe { (Rt::from_thread(th), slice_parts(parts, count)) };
    unit_to_abi(list::set_slice(rt, list, start, stop, step, value))
}

/// `BUILD_STR A, B, C`: bulk-concatenates the formatted string window.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn BUILD_STR(st: &mut St, o: impl Operands) -> Ctl {
    let count = o.c();
    let result = if count == 0 {
        cold_path();
        // SAFETY: th is the running runtime; reading a singleton cannot collect.
        unsafe { Rt::from_thread_ref(st.th) }
            .shared()
            .consts
            .empty_str
    } else if count == 1 {
        // SAFETY: B is a verified register.
        let value = unsafe { st.r(o.b()) };
        if value.is_str() {
            value
        } else {
            // SAFETY: the running frame's K block names its code.
            let js = unsafe { running_code(st) }.has_flags(CodeFlags::JS);
            slow!(st, o, build_str(st.th, st.base.wrapping_add(o.b()), count, js))
        }
    } else {
        // SAFETY: the running frame's K block names its code.
        let js = unsafe { running_code(st) }.has_flags(CodeFlags::JS);
        slow!(st, o, build_str(st.th, st.base.wrapping_add(o.b()), count, js))
    };
    // SAFETY: A is verified and every input has been read.
    unsafe { st.w(o.a(), result) };
    Ctl::Next
}

type Mutation = unsafe extern "C" fn(*mut Thread, Value, Value) -> u64;

#[inline(always)]
unsafe fn mutate(st: &mut St, o: impl Operands, helper: Mutation) -> Ctl {
    // SAFETY: both operands are verified registers (H1).
    let (target, source) = unsafe { (st.r(o.a()), st.r(o.d())) };
    let _ = slow!(st, o, helper(st.th, target, source));
    Ctl::Next
}

macro_rules! mutations {
    ($(($name:ident, $helper:ident)),* $(,)?) => {$(
        #[doc = concat!("`", stringify!($name), " A, D`: mutates the compiler-built container in R[A].")]
        ///
        /// # Safety
        /// Handler-body contract.
        #[inline(always)]
        pub unsafe fn $name(st: &mut St, o: impl Operands) -> Ctl {
            // SAFETY: handler-body contract.
            unsafe { mutate(st, o, $helper) }
        }
    )*};
}
mutations! {
    (SET_ADD, set_add), (LIST_EXTEND, list_extend), (SET_UPDATE, set_update),
    (DICT_UPDATE, dict_update),
}

/// `LIST_APPEND A, D`: appends R[D] to the compiler-built list in R[A].
///
/// With spare capacity the append is a leaf (`list::append_unwatched`, after the
/// barrier test); a full list grows through the slow path.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn LIST_APPEND(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: both operands are verified registers (H1).
    let (target, source) = unsafe { (st.r(o.a()), st.r(o.d())) };
    if let Some(list) = Gc::<List>::exact(target)
        && !watched_store(list.header_ptr(), source)
        // SAFETY: the store needs no barrier (tested just above); the append allocates nothing.
        && unsafe { list::append_unwatched(list, source) }
    {
        return Ctl::Next;
    }
    let _ = slow!(st, o, list_append(st.th, target, source));
    Ctl::Next
}

/// `DICT_SET A, B, C`: stores R[C] under R[B] in the exact dict R[A].
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn DICT_SET(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: every input register is verified (H1).
    let (target, key, value) = unsafe { (st.r(o.a()), st.r(o.b()), st.r(o.c())) };
    let _ = slow!(st, o, dict_set(st.th, target, key, value));
    Ctl::Next
}

/// `FORMAT_VALUE A, B, C + X`: conversion and formatting, preserving valid str subclasses.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn FORMAT_VALUE(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: B is verified and the X flags word exists.
    let (value, flags) = unsafe { (st.r(o.b()), st.fetch().bits()) };
    let spec = if flags & FORMAT_HAS_SPEC != 0 {
        // SAFETY: C is the verified format-spec register when the flag is set.
        unsafe { st.r(o.c()) }
    } else {
        Value::UNBOUND
    };
    let result = if flags == CONVERSION_NONE && value.is_str() {
        value
    } else {
        slow!(st, o, format_value(st.th, value, spec, flags & 3))
    };
    // SAFETY: A is verified; formatting and conversion both succeeded.
    unsafe { st.w(o.a(), result) };
    Ctl::Next
}

/// Constructs an exact list from a rooted register window.
///
/// # Safety
/// The frame is published; items/count identify a verified window.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn build_list(th: *mut Thread, items: *const Value, count: usize) -> u64 {
    // SAFETY: caller contract.
    let (rt, items) = unsafe { (Rt::from_thread(th), values(items, count)) };
    to_abi(list::from_slice(rt, items))
}

/// Constructs an exact tuple from a rooted register window.
///
/// # Safety
/// As `build_list`.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn build_tuple(th: *mut Thread, items: *const Value, count: usize) -> u64 {
    // SAFETY: caller contract.
    let (rt, items) = unsafe { (Rt::from_thread(th), values(items, count)) };
    to_abi(tuple::from_slice(rt, items))
}

/// Inserts a rooted window into a fresh set in expression order.
///
/// # Safety
/// As `build_list`.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn build_set(th: *mut Thread, items: *const Value, count: usize) -> u64 {
    // SAFETY: caller contract.
    let (rt, items) = unsafe { (Rt::from_thread(th), values(items, count)) };
    let result = (|| {
        let result = set::new(rt)?;
        let target = Gc::<Set>::downcast(result).expect("new exact set");
        for &item in items {
            set::add(rt, target, item)?;
        }
        Ok(result)
    })();
    to_abi(result)
}

/// Inserts a rooted key/value-pair window into a fresh dict in expression order.
///
/// # Safety
/// The frame is published; items points to 2*count verified slots.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn build_dict(th: *mut Thread, items: *const Value, count: usize) -> u64 {
    // SAFETY: caller contract.
    let (rt, items) = unsafe { (Rt::from_thread(th), values(items, count * 2)) };
    let result = (|| {
        let result = dict::new(rt)?;
        let target = Gc::<Dict>::exact(result).expect("new exact dict");
        for pair in items.as_chunks::<2>().0 {
            let (key, value) = (pair[0], pair[1]);
            dict::setitem(rt, target, key, value)?;
        }
        Ok(result)
    })();
    to_abi(result)
}

/// Constructs a slice without converting or validating its components.
///
/// # Safety
/// The frame is published; items points to count (2 or 3) verified slots.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn build_slice(th: *mut Thread, items: *const Value, count: usize) -> u64 {
    // SAFETY: caller contract; all inputs are read before allocation.
    let (rt, items) = unsafe { (Rt::from_thread(th), values(items, count)) };
    let (start, stop, step) = (
        items[0],
        items[1],
        if count == 3 { items[2] } else { Value::NONE },
    );
    to_abi(slice::new(rt, start, stop, step))
}

/// Bulk-concatenates a rooted register window through the sole formatting implementation.
/// In JS code (`js`, a template literal) a lone high surrogate ending one part and a lone
/// low surrogate starting the next form one code point, as UTF-16 concatenation does.
///
/// # Safety
/// As `build_list`.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn build_str(th: *mut Thread, items: *const Value, count: usize, js: bool) -> u64 {
    // SAFETY: caller contract.
    let (rt, items) = unsafe { (Rt::from_thread(th), values(items, count)) };
    to_abi(if js { format::build_js_str(rt, items) } else { format::build_str(rt, items) })
}

/// Appends an item to the exact list the compiler built.
///
/// # Safety
/// The frame is published; target is an exact list.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn list_append(th: *mut Thread, target: Value, item: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { Rt::from_thread(th) };
    unit_to_abi(list::append(
        rt,
        Gc::<List>::exact(target).expect("compiler list"),
        item,
    ))
}

/// Adds an item to the set the compiler built.
///
/// The target is usually a set display, but `__conditional_annotations__` is an ordinary
/// name user code can rebind, so a non-set raises `TypeError` like CPython's `SET_ADD`.
///
/// # Safety
/// The frame is published.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn set_add(th: *mut Thread, target: Value, item: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { Rt::from_thread(th) };
    let Some(set) = Gc::<Set>::downcast(target) else {
        return to_abi(Err(rt.raise(
            Exc::TypeError,
            format_args!("'{}' object is not a set", rt.type_name(target)),
        )));
    };
    unit_to_abi(set::add(rt, set, item))
}

/// Extends a list for a starred display, preserving exceptions raised by user iterators.
///
/// # Safety
/// The frame is published; target is an exact list.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn list_extend(th: *mut Thread, target: Value, source: Value) -> u64 {
    // SAFETY: caller contract: published frame.
    let rt = unsafe { Rt::from_thread(th) };
    let target = Gc::<List>::exact(target).expect("compiler list");
    // SAFETY: the published frame holds its function in FUNC_SLOT.
    if !source.is_tuple() && unsafe { frame_function(header(rt.th.base, FUNC_SLOT)) }.code().has_flags(CodeFlags::JS) {
        return unit_to_abi(crate::js_runtime::spread_into(rt, target, source));
    }
    let ty = rt.type_of(source);
    if ty.slot(Slot::Iter).is_none() && !objects::container::sequence_item(ty) {
        return to_abi(Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "Value after * must be an iterable, not {}",
                rt.type_name(source)
            ),
        )));
    }
    unit_to_abi(list::extend(rt, target, source))
}

/// Updates a set through the object runtime's iterable/hash/reentrancy implementation.
///
/// # Safety
/// The frame is published; target is an exact set.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn set_update(th: *mut Thread, target: Value, source: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { Rt::from_thread(th) };
    unit_to_abi(set::update(
        rt,
        Gc::<Set>::downcast(target).expect("compiler set"),
        source,
    ))
}

/// Updates a dict from a mapping only, not from an iterable of pairs.
///
/// # Safety
/// The frame is published; target is an exact dict.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn dict_update(th: *mut Thread, target: Value, source: Value) -> u64 {
    // SAFETY: caller contract: a published frame owns the current function.
    let rt = unsafe { Rt::from_thread(th) };
    let target = Gc::<Dict>::exact(target).expect("compiler dict");
    let function = unsafe { frame_function(header(rt.th.base, FUNC_SLOT)) };
    let result = if function.code().has_flags(CodeFlags::JS) {
        crate::js_runtime::spread_object(rt, target, source)
    } else {
        dict::update_mapping(rt, target, source)
    };
    unit_to_abi(result)
}

/// Stores one key/value pair through the dict's normal hash/compare protocol.
///
/// # Safety
/// The frame is published; target is an exact dict.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn dict_set(th: *mut Thread, target: Value, key: Value, value: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { Rt::from_thread(th) };
    unit_to_abi(dict::setitem(
        rt,
        Gc::<Dict>::exact(target).expect("compiler dict"),
        key,
        value,
    ))
}

/// Converts and formats one value; UNBOUND denotes the omitted format spec.
///
/// # Safety
/// The frame is published and conversion is a verified 0..=3 flag.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn format_value(
    th: *mut Thread,
    value: Value,
    spec: Value,
    conversion: u32,
) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { Rt::from_thread(th) };
    to_abi(format::format_value(rt, value, spec, conversion))
}
