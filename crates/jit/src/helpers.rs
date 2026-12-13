//! The runtime helpers a trace may call (jit-ir.md §6): the call table that `CALL*`
//! instructions index by [`CallId`], the `extern "C"` entry points behind it, and the
//! recorder's call emission ([`call`]).
//!
//! Every entry follows the platform C ABI with the thread first when it takes one (D3). A
//! helper that may allocate, raise, run Python or explicitly needs the current frame runs
//! with `th.pc`/`th.base` published by the trace ([`Effects::publishes`]); a raising helper returns
//! `Value::ERR` with the exception pending and the recorder follows it with `ERRCHK`. Helpers
//! with a documented precondition rely on guards the recorder emits before the call.

use core::hint::cold_path;
use core::ptr::NonNull;
use core::slice;
use std::sync::LazyLock;

pub(crate) mod map_sum;

/// Defines both the IDs and the ordered table rows for one family of JavaScript calls.
/// The recorder, verifier, and native backends all index the same dense table.
macro_rules! js_helpers {
    ($group:ident; $($(#[$doc:meta])* $id:ident => ($name:literal, $function:path, $args:expr, $ret:expr, $effects:expr)),+ $(,)?) => {
        #[allow(non_camel_case_types, reason = "row names match their CallId constants")]
        #[repr(u16)]
        enum Row { $($id),+ }
        pub(super) const COUNT: usize = [$($name),+].len();
        $(
            $(#[$doc])*
            pub(crate) const $id: $crate::ir::CallId =
                $crate::ir::CallId(super::js_base::$group + Row::$id as u16);
        )+
        pub(super) fn rows() -> [$crate::ir::CallInfo; COUNT] {
            [$($crate::ir::CallInfo {
                name: $name,
                addr: $function as *const () as usize,
                args: $args,
                ret: $ret,
                effects: $effects,
                result: $crate::ir::RetAbi::Exact,
            }),+]
        }
    };
}
pub(crate) use js_helpers;

pub(crate) mod bigint;
pub(crate) mod constructors;
pub(crate) mod members;
pub(crate) mod natives;
pub(crate) mod shapes;
pub mod typed;

/// Offsets into the shared native call table. Families own their local ordering.
#[allow(non_upper_case_globals, reason = "base names match their helper modules")]
mod js_base {
    pub(super) const constructors: u16 = super::CORE_COUNT as u16;
    pub(super) const members: u16 = constructors + super::constructors::COUNT as u16;
    pub(super) const natives: u16 = members + super::members::COUNT as u16;
    pub(super) const shapes: u16 = natives + super::natives::COUNT as u16;
    pub(super) const bigint: u16 = shapes + super::shapes::COUNT as u16;
}

const CORE_COUNT: usize = BUFFER_LEN.0 as usize + 1;
const HELPER_COUNT: usize = js_base::bigint as usize + bigint::COUNT;


use abi::{GcHeader, Kind, Thread, Value};
use objects::buffer::CountedContiguousFn;
use objects::compare::RichOp;
use objects::descr::{self, NativeEntry};
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::string::{self, Str};
use objects::tuple::Tuple;
use objects::{BinOp, BuiltinType, Gc, PyResult, Rt, Type, attribute, container, float, instance};
use objects::{ForeignFn, MethodDef, MethodKind, NativeFn, lookup_to_abi, number};
use objects::{format, range, set, to_abi, tuple, unit_to_abi};
use vm::VmThread;
use vm::generator::{self, AnyGen};

use crate::ir::{ArgKind, CallId, CallInfo, Effects, IrError, IrOp, IrRef, IrType, RetAbi};
use crate::record::{Abort, RecResult, Recorder};

/// The `CALLG` stepping entry (`vm::jit_api::x2_jit_step`): `(th, pc, base)`; runs one
/// instruction and publishes the next boundary.
pub const STEP: CallId = CallId(0);
/// The write barrier's slow path for `OBAR`: `(th, owner)` remembers an old owner.
pub const BARRIER: CallId = CallId(1);
/// Python's `float // float` for a nonzero divisor.
pub const FLT_FLOORDIV: CallId = CallId(2);
/// Python's `float % float` for a nonzero divisor.
pub const FLT_MOD: CallId = CallId(3);
/// Python's `float ** float`: a `val` (a float, a complex for a negative base with a
/// fractional exponent) or `ERR`.
pub const FLT_POW: CallId = CallId(4);
/// The C library's `sin` (`math.sin` of a finite float).
pub const SIN: CallId = CallId(5);
/// The C library's `cos` (`math.cos` of a finite float).
pub const COS: CallId = CallId(6);
/// `dict[key]` for an exact dict without Python hashing or equality: the value, or
/// `MISSING` when the key is absent or needs Python.
pub const DICT_GET: CallId = CallId(7);
/// `dict[key] = value` for an exact dict without Python hashing or equality: `None`,
/// `MISSING` when the key needs Python (nothing stored), or `ERR`.
pub const DICT_SET: CallId = CallId(8);
/// `range(start, stop, step)` of three ints: the new range, or `MISSING` with nothing pending
/// (a zero step, `MemoryError`): the trace exits and the interpreter's call raises.
pub const RANGE_NEW: CallId = CallId(9);
/// A binary operator (`I32` operand: the [`BinOp`] number) on two exact numbers (int, bool,
/// big int, float): the result or `ERR`; never runs Python.
pub const NUM_BINARY: CallId = CallId(10);
/// The allocation behind an unsunk `NEWTUPLE`.
///
/// A new exact tuple of `n` (an `I64`) `None` items, filled by the trace's stores; `MISSING`
/// with nothing pending when the allocation fails (the trace exits and the interpreter
/// re-executes the instruction).
pub const ALLOC_TUPLE: CallId = CallId(11);
/// `list.append(item)` on an exact list: `None` or `ERR`.
pub const LIST_APPEND: CallId = CallId(12);
/// Generic `getattr(object, name)`: the value or `ERR`; may run Python.
pub const GETATTR: CallId = CallId(13);
/// Generic `setattr(object, name, value)`: `None` or `ERR`; may run Python.
pub const SETATTR: CallId = CallId(14);
/// Generic `object[key]`: the value or `ERR`; may run Python.
pub const GETITEM: CallId = CallId(15);
/// Generic `object[key] = value`: `None` or `ERR`; may run Python.
pub const SETITEM: CallId = CallId(16);
/// Generic `next(iterator)`: the item, `MISSING` when exhausted, or `ERR`; may run Python.
pub const ITER_NEXT: CallId = CallId(17);
/// Generic call `(callee, args, nargs, kwnames)` of `nargs` values at `args` (the last
/// `len(kwnames)` of them keyword values): the result or `ERR`; may run Python.
pub const CALL: CallId = CallId(18);
/// `set.add(item)` on an exact set when the item hashes and compares without Python
/// ([`set::lookup_fast`]): `None`, `MISSING` (needs Python, nothing added) or `ERR`.
pub const SET_ADD: CallId = CallId(19);
/// `del dict[key]` on an exact dict holding `key`, found without Python: `None`, or
/// `MISSING` (absent or needs Python, nothing deleted).
pub const DICT_DEL: CallId = CallId(20);
/// `item in container` decided without Python ([`contains_leaf`]): `True`, `False` or
/// `MISSING`.
pub const CONTAINS: CallId = CallId(21);
/// The concatenation of two exact strs: the new str or `ERR`.
pub const STR_CONCAT: CallId = CallId(22);
/// `FORMAT_VALUE` of an int, big int, float, exact str, bool or `None` (`I32` conversion
/// 0–3; the spec an exact str or `UNBOUND`): the str or `ERR`; never runs Python.
pub const FORMAT: CallId = CallId(23);
/// `next()` of an exact `enumerate`/`zip` over builtin leaf iterators.
///
/// The sources are builtin sequence, range, dict or set iterators (checked by the helper):
/// the row tuple, `MISSING` (exhausted, or another source: nothing advanced) or `ERR`.
pub const ITER_NEXT_LEAF: CallId = CallId(24);
/// The allocation behind an unsunk `NEWLIST`.
///
/// A new exact list of length `n` (an `I64`), items `None`, filled by the trace's stores;
/// `MISSING` with nothing pending on failure.
pub const ALLOC_LIST: CallId = CallId(25);
/// The allocation behind an unsunk `NEWOBJ`.
///
/// A new instance of `class` (the raw address of the `KOBJ` `Instance`-family class) whose
/// first `slots` (an `I64`, at most the class's inline capacity) inline values are bound to
/// `None` (as `exit.rs` binds a sunk object's), filled by the trace's stores; `MISSING` with
/// nothing pending on failure.
pub const ALLOC_OBJECT: CallId = CallId(26);
/// An opaque call `callable(a0, a1, a2)` of its first `nargs` (`I64`, at most 3) arguments.
///
/// Any callable, run to completion (a nested activation for Python): the result or `ERR`
/// (the `ERRCHK` exit resumes the interpreter's unwinder at the call).
pub const CALL_PYTHON: CallId = CallId(27);
/// An opaque call with its positional and keyword values in a tuple and the keyword names
/// (`None` or a tuple of str): the result or `ERR`.
pub const CALL_PYTHON_ARGS: CallId = CallId(28);
/// `text[index]` of an exact str and an int: the shared one-character str, or `MISSING`
/// (out of range, a code point above U+00FF: the interpreter decides).
pub const STR_ITEM: CallId = CallId(29);
/// `ord(text)` of an exact one-character str: the int, or `MISSING`.
pub const ORD: CallId = CallId(30);
/// `key in s` for a set or frozenset `s` whose exact type the recorder guarded.
///
/// The key is an immediate number or exact str ([`set::contains_known`]): `True`, `False`, or `MISSING`
/// when a candidate with an equal hash needs Python. Reads only.
pub const SET_CONTAINS: CallId = CallId(31);
/// `separator.join(items)` of an exact str and an exact tuple or list of at most
/// [`JOIN_MAX`] exact strs: the str, `MISSING` (another shape: the interpreter decides) or
/// `ERR`.
pub const STR_JOIN: CallId = CallId(32);
/// `template % args` of an exact str and a value (or tuple of values) that formats without
/// Python ([`percent_leaf`]): the str, `MISSING` or `ERR`.
pub const STR_MOD: CallId = CallId(33);
/// `next(generator)` of any iterator, run to completion (a generator resumes in a nested
/// activation): the item, `MISSING` when exhausted, or `ERR`.
pub const GEN_NEXT: CallId = CallId(34);
/// The entry of `key` in a dict's own table, decided without Python.
///
/// The table is an exact dict's or a dict subclass instance's whose type the recorder guarded.
/// The result is the value, `MISSING` when the key is
/// absent, `UNBOUND` when deciding needs Python (a key's `__hash__`/`__eq__`).
pub const DICT_LOOKUP: CallId = CallId(35);
/// A class whose construction from these arguments runs no Python, called.
///
/// `enumerate`, `zip`, `reversed`, `list`, `tuple` of exact lists, tuples, strs or dicts,
/// `str`, `int`, `float` of one exact int, float or str, or an exception class with native
/// `__new__`/`__init__` (`nargs` an `I64`, 0 to 2; the recorder guards the shapes): the new
/// object or `ERR`.
pub const NEW_BUILTIN: CallId = CallId(37);
/// `a == b` of two exact strs (guarded by the recorder).
///
/// `True` or `False`, identity first as interned strs compare. Pure.
pub const STR_EQ: CallId = CallId(38);
/// The next item of an exact str iterator (`objects::seqiter::str_next`).
///
/// The shared one-character str, `MISSING` when exhausted (the iterator then holds no str,
/// as the interpreter's step leaves it), or `UNBOUND` when the item needs the general path
/// (a code point above U+00FF; nothing advanced).
pub const STR_NEXT: CallId = CallId(39);
/// `iter(x)` of an exact list, tuple, str, dict, dict view or range.
///
/// The recorder guards the kind; the new builtin iterator, or `MISSING` with nothing pending
/// when it fails (the trace exits and the interpreter re-executes the instruction, which
/// raises in its own frame: no `ERRCHK`, so generator bodies may use it); runs no Python.
pub const NEW_ITER: CallId = CallId(40);
/// `next()` of an exact dict key, value or item iterator or a set iterator.
///
/// The item (a fresh tuple for items), `MISSING` when exhausted (sticky), or `ERR` (the
/// container changed size during iteration); runs no Python.
pub const CONTAINER_NEXT: CallId = CallId(41);
/// A new empty exact dict, or `ERR`.
pub const NEW_DICT: CallId = CallId(42);
/// `seq[start:stop:step]` of an exact list, tuple, str or bytes with int or `None` parts.
///
/// The interpreter's fused `BUILD_SLICE` + `GET_ITEM`, or a slice never materialised: the
/// new sequence, `ERR`, or `UNBOUND` (another container or part kind; nothing happened).
pub const SLICE_GET: CallId = CallId(43);
/// `list[start:stop:step] = value` of an exact list from an exact list or tuple.
///
/// With int or `None` parts: `None`, `ERR`, or `UNBOUND` (anything else; nothing happened).
pub const LIST_SET_SLICE: CallId = CallId(44);
/// A new slice object of the parts (`BUILD_SLICE` that does not fuse), or `ERR`.
pub const NEW_SLICE: CallId = CallId(45);
/// `seq[key]` for a slice object `key` and an exact list, tuple, str or bytes.
///
/// As [`SLICE_GET`] on the slice's parts (int or `None`).
pub const ITEM_SLICE: CallId = CallId(46);
/// A whitelisted method of an exact builtin str, list or dict.
///
/// The recorder's `NATIVE_METHODS`, whose arguments are guarded to kinds the method handles
/// without Python: `callee(receiver, a0, a1, a2)` with trailing `MISSING` arguments omitted;
/// the result or `ERR`.
pub const NATIVE_METHOD: CallId = CallId(47);
/// `MAKE_FUNCTION` with its window passed by value.
///
/// A new function of `code` (an exact code object) in `parent`'s globals and builtins, with
/// `spec` (an `I64`, the encoded `K[C]`) inputs and closure cells taken in order from `w0`,
/// `w1` (at most two window values; checked by the recorder); the function or `ERR`.
pub const MAKE_FUNCTION: CallId = CallId(48);
/// `LOAD_GLOBAL`'s uncached lookup of the interned str `name`.
///
/// In the exact dict `globals`, then `builtins`, as the interpreter's uncached path does:
/// the value, or `UNBOUND` when the name is in neither, a namespace is not an exact dict, or
/// the value is a lazy import (the interpreter's path raises or resolves it). Reads only.
pub const GLOBAL_LOOKUP: CallId = CallId(49);
/// `set.remove(key)` or `set.discard(key)` on an exact set.
///
/// `missing_ok` (an `I64`) is 0 for `remove`, 1 for `discard`; the probe for `key` must run
/// no Python (`set::remove_fast`): `None`, or `UNBOUND` when the probe needs Python or
/// `remove`'s key is absent (the interpreter raises); nothing changed then. Never allocates
/// or raises.
pub const SET_REMOVE: CallId = CallId(50);
/// `seq[start:stop][::-1]` built at once (a fused slice copy and its reversal).
///
/// Of an exact list, tuple, str or bytes with int or `None` parts: the new sequence, `ERR`,
/// or `UNBOUND` (another container or part kind; nothing happened).
pub const SLICE_REV: CallId = CallId(51);
/// `list[start:stop] = list[start:stop][::-1]` as one in-place reversal.
///
/// Of an exact list with int or `None` parts (a fused copy, reversal and store back): the
/// normalised range reversed in place; `None`, or `UNBOUND` (another container or part
/// kind; nothing happened).
pub const LIST_REVERSE_RANGE: CallId = CallId(52);
/// `seq[slice][::-1]` built at once for a slice object without a step.
///
/// As [`SLICE_REV`] on the slice's int or `None` start and stop; `UNBOUND` for anything
/// else.
pub const SLICE_REV_BY: CallId = CallId(53);
/// `a op b` of two exact numbers, any of them a big int (an int beyond the immediate range).
///
/// `op` is an `objects::BinOp` index (an `I32`): the result (a boxed `val`: an immediate or
/// big int, or a float), `ERR` (`ZeroDivisionError`, a negative shift count, `MemoryError`),
/// or `UNBOUND` when an operand is not an exact int, bool or float (nothing happened).
pub const NUM_ARITH: CallId = CallId(54);
/// `a op b` of two exact numbers compared without Python (big ints included).
///
/// `op` indexes [`RICH_OPS`] (an `I32`): `True` or `False`, or `UNBOUND` when an operand is
/// not an exact int, bool or float. Pure.
pub const NUM_COMPARE: CallId = CallId(55);
/// A wide int (an `I64`, the unshifted Python value) as a `Value`.
///
/// The immediate int when it fits, else a new big int (`MISSING` when that allocation fails,
/// with the `MemoryError` dropped so the re-executed instruction raises it).
pub const BOX_WIDE: CallId = CallId(56);
/// `EXC_ENTER`'s swap of the handled exception: the previous one, with `value` installed.
///
/// What the interpreter's `EXC_ENTER` does (`top_handled`, then `set_top_handled`); no
/// allocation, no raise.
pub const EXC_SWAP: CallId = CallId(57);
/// `EXC_LEAVE`'s restore of the handled exception `value`; returns `None`.
pub const EXC_SET: CallId = CallId(58);
/// An exception raised in the loop frame, taken to the handler covering it.
///
/// `vm::unwind::raise_caught` with the exception, the loop frame's function and the word
/// offset `pc` (an immediate int) it raises at: the exception for the handler's `exc_dst`,
/// or `UNBOUND` while tracing is active (nothing done). Never raises.
pub const RAISE_CAUGHT: CallId = CallId(59);
/// The exception an operation the recorder proved raising raises, built as the interpreter
/// builds it.
///
/// `kind` (an `I64`) 0: `a[b]` (`container::getitem`); 1: `a(b)` (`objects::call::call`, a
/// native callee): the materialised exception instance taken out of the runtime (nothing
/// left pending, no `__context__`), or `UNBOUND` when the operation did not raise.
pub const RAISED_BY: CallId = CallId(60);
/// The concatenation of `n & 0xff` (2 to 4) exact strs at once, one allocation.
///
/// A fused chain `a + b + c` and `BUILD_STR`'s pieces share one identity rule: a result with
/// one non-empty part is that part, an empty result the shared empty str. The str or `ERR`;
/// `UNBOUND` when a part is not an exact str (nothing happened).
pub const STR_BUILD: CallId = CallId(61);

/// `sep.join((i0, …))` of an exact str separator over `n` (an `I64`, 1 to 3) exact strs.
///
/// The items of a tuple the trace built (passed directly, so the tuple itself is sunk): the
/// joined str or `ERR`; `UNBOUND` when an item or the separator is not an exact str.
pub const STR_JOIN_ITEMS: CallId = CallId(62);

/// `exception` raised through the trace's inlined frames into a handler of the loop frame.
///
/// `vm::unwind::raise_through_shared` (the frames' locals in one tuple): `shape` a constant
/// exact tuple `(f1, pc1, …, fk, pck,
/// loop_function, loop_pc)` (inlined frames innermost first, pcs as ints), `locals` an exact
/// tuple of every inlined frame's `nlocals` slot values in the same order. The exception
/// for the handler's `exc_dst`, or `UNBOUND` (malformed input, or tracing active: nothing
/// done). Never raises.
pub const RAISE_THROUGH: CallId = CallId(63);
/// `cls(a0, …)` through the class's direct constructor (`objects::typeops::direct_construct`:
/// `type.__call__` minus the checks the recorder's class identity and version guards proved).
///
/// `nargs & 0xff` (an `I64`) 0 to 2 positional arguments: the instance or `ERR`; `UNBOUND`
/// when the class has no direct constructor (nothing happened). With [`NEW_DIRECT_ALLOCATES`]
/// set in `nargs` the class is not checked again: it is an exception class whose call only
/// allocates (`objects::exceptions::allocates_only`), at the version the recorder guarded.
pub const NEW_DIRECT: CallId = CallId(64);
/// `obj.name` through the builtin `getset_descriptor` `descriptor` of a base of `type(obj)`
/// (`objects::descr::getset_get`; the recorder guarded the receiver's type version).
///
/// The value or `ERR`.
pub const GETSET_GET: CallId = CallId(65);
/// `DICT_MERGE` of an exact dict whose keys are all exact strs into the exact dict `target`.
///
/// `target` is a `**` pack being built; the merge happens when none of them is in `target` yet: `None`, `MISSING` (another
/// shape or a repeated keyword: nothing merged, the interpreter raises) or `ERR`.
pub const DICT_MERGE_STR: CallId = CallId(66);
/// `LIST_EXTEND` of the exact list `target` by an exact list or tuple (no Python runs):
/// `None`, `MISSING` (another source: nothing changed) or `ERR`.
pub const LIST_EXTEND: CallId = CallId(67);
/// `FORMAT_VALUE` of an int, float or exact str by a spec the recorder parsed into a word
/// (`objects::format::compact_spec`, an `I64`) for the kind the trace guards: the str or
/// `ERR`; never runs Python.
pub const FORMAT_SPEC: CallId = CallId(68);
/// `BUILD_STR` by a plan, an exact tuple of at most [`STR_PLAN_ITEMS`] items.
///
/// Calls `objects::format::build_plan`: an exact str is copied, `None` takes the next of the four
/// values (an exact str), two ints (a compact format word's halves) format the next value in
/// place.
///
/// The new str (`BUILD_STR`'s identity rule) or `ERR`; `UNBOUND` when the plan or a value is
/// malformed (nothing happened).
pub const STR_PLAN: CallId = CallId(69);
/// The address of the float sum of the sink feeding the generator `g`, or 0.
///
/// Calls `vm::generator::feed_float_sum`. A fed `YIELD` of a float adds into the sum, a fed `YIELD` of a float adds into in place; 0
/// when there is none. Pure for a trace: the sink and the address are fixed for the whole
/// `consume` run the trace runs in.
pub const FEED_FLOAT_SUM: CallId = CallId(70);
/// A fresh generator (coroutine, async generator) of the exact resumable function `func`.
///
/// Calls `vm::generator::alloc` (state `Created`): slot 0 is the object, the `nargs` parameter
/// slots from the code's `param_base` hold `None` and the image top covers them, for the trace
/// to store the arguments into. The object, or `MISSING` with nothing pending (`MemoryError`,
/// a coroutine origin that raised): the trace exits and the interpreter's call raises.
pub const GEN_NEW: CallId = CallId(71);
/// Pushes the suspended generator `g` as the `GEN` frame of the Python resumer at `caller`.
///
/// The trace left it at a resume point (`vm::generator::push_traced`): `ret` is the
/// resuming instruction's next word, the last argument packs `ret_dst | flags << 16 | frames
/// << 24 | room << 32` (`frames`, `room`: the inlined frames and slots the target trace needs
/// from the new base). The new frame's base (also in `th.base`), or 0 with nothing done.
pub const GEN_PUSH: CallId = CallId(72);
/// Finishes the running generator `g` of the innermost `GEN` frame.
///
/// Calls `vm::generator::finish_object` (state `Finished`, image dropped, its handled-exception
/// entry unlinked); the frame itself is popped by the trace's return link.
pub const GEN_RETIRE: CallId = CallId(73);
/// The value of an exact int (immediate, or a big int within 64 bits) as a wide int.
///
/// The wide int is an `i64` (jit-ir.md §2.1); `i64::MIN` for any other value and for -2**63 itself, which the
/// caller guards against. Pure: ints are immutable and the argument keeps the object alive.
pub const UNBOX_WIDE: CallId = CallId(74);
/// `a + b` of two exact lists (`objects::list::concat`): the new list or `ERR`.
pub const LIST_CONCAT: CallId = CallId(75);
/// Stable address of the summing sink's native integer accumulator, or null for other
/// sinks. Pure within the feed activation; the mode at that address is mutable.
pub const FEED_INT_SUM: CallId = CallId(76);
/// The number of whitespace-separated fields of an exact str.
///
/// With `upper` set, the
/// receiver stands for its uppercase result, which is valid only for ASCII. Returns -1
/// when the shape does not match. The recorder guards elision before using the count.
pub const STR_SPLIT_COUNT: CallId = CallId(77);
/// Code-point length of a `STR_PLAN` over exact strings and immediate integers; -1 if
/// unsupported or allocation tracing is active. No text is rendered or allocated.
pub const STR_PLAN_LEN: CallId = CallId(78);
/// Whether an exact list still contains precisely the immutable Value references in a
/// trace-rooted tuple, in order. Reads the live list on every potentially changed version.
pub const LIST_ITEMS_MATCH: CallId = CallId(79);
/// Allocate the unsunk `NEWSTR`'s fresh exact copy of a constant template, or `MISSING`.
pub const STR_COPY: CallId = CallId(80);
/// Allocate a compact exact dict with the supplied immutable template and None values.
pub const ALLOC_COMPACT_DICT: CallId = CallId(81);
/// Withdraws the finished generator `g` from finalization when it is registered.
///
/// An inlined body's `RETURN` just stored its finished state
/// (`vm::generator::withdraw_finalizer`); never allocates or raises.
pub const GEN_WITHDRAW: CallId = CallId(82);
/// `min(xs)` (`I64` 0), `max(xs)` (1) or `sum(xs)` (2) of the exact list or tuple `xs`, or
/// `sum(d.values())` of an exact `dict_values` view of an exact dict.
///
/// Only without Python: every item an immediate int (or, for `min`/`max`, every item a float, compared as
/// the builtins do, the first of equal items winning), and an int sum within the immediate
/// range. The result, or `MISSING` for anything else (nothing happened).
pub const SEQ_FOLD: CallId = CallId(83);
/// `ABAR` slow path for lists: `(th, owner, physical_index)`.
pub const LIST_BARRIER: CallId = CallId(84);
/// `ABAR` slow path for dicts: `(th, owner, physical_index)`.
pub const DICT_BARRIER: CallId = CallId(85);
/// One step of a builtin dict iterator (its exact type guarded) whose entry the trace loads.
///
/// Returns the address of the entry's key word, its value word next ([`dict::next_entry_slot`]); 0
/// once exhausted, [`DICT_ITER_RAISES`] when the step raises (nothing moved). The `I64` mode
/// can guard exhaustion or the owner of a fused items row. Every outcome the trace's guard
/// rejects leaves the iterator as it was, except for sticky exhaustion. Never allocates or
/// raises; the address is read before anything can allocate.
pub const DICT_ITER_NEXT: CallId = CallId(86);
/// [`DICT_ITER_NEXT`] mode: only take the step if the iterator is exhausted.
pub const DICT_ITER_END_ONLY: i64 = 1;
/// [`DICT_ITER_NEXT`] mode: only take the step if the iterator owns an exact dict.
pub const DICT_ITER_EXACT_SOURCE: i64 = 2;
/// [`DICT_ITER_NEXT`]'s result when the interpreter's step raises, or when it was not taken.
pub const DICT_ITER_RAISES: usize = 1;
/// `await x`'s iterator for an exact native awaitable (`vm::coro::is_native_awaitable`: its
/// `__await__` runs no Python): the iterator or `ERR`.
pub const AWAIT_ITER: CallId = CallId(87);
/// One `SEND` of `None` into the native iterator `it` (`vm::coro::native_send`) when it now
/// returns its result: the result, `MISSING` with nothing done when it would not (no native
/// step, not ready), or `ERR`.
pub const NATIVE_SEND_READY: CallId = CallId(88);
/// `asend()`/`__anext__()`'s hook lookup on the async generator `g`
/// (`vm::coro::init_agen_hooks`: `firstiter` may run Python): `None` or `ERR`.
pub const AGEN_HOOKS: CallId = CallId(90);
/// The async generator `g` returned in a recorded `asend` step (`vm::coro::agen_exhausted`):
/// closed, and the `StopAsyncIteration` for its consumer's handler (not raised), or `ERR`.
pub const AGEN_EXHAUSTED: CallId = CallId(91);
/// Registers the generator `g`, which the trace suspends where the interpreter's `suspend`
/// would register it, for finalization (`vm::generator::register_for_finalization`).
pub const GEN_REGISTER: CallId = CallId(92);
/// `await x` of an exact native awaitable (`vm::coro::native_awaitable`) whose result is
/// ready.
///
/// Returns the result (with the effects `__await__` and the first send have), or `MISSING` with
/// nothing done.
pub const AWAIT_READY: CallId = CallId(93);
/// `iter(range(start, stop, step))` of three immediate ints, made without the range.
///
/// Calls `objects::range::iter_small`: the `range_iterator`, or `MISSING` with nothing pending (a
/// zero step, other parts, `MemoryError`): the trace exits and the interpreter re-executes the
/// `range` call.
pub const RANGE_ITER: CallId = CallId(94);
/// `sorted(items)`, `set(items)`, `frozenset(items)` or `dict(items)` of the exact tuple `items`.
///
/// The ids are [`BUILD_SORTED`], [`BUILD_SET`], [`BUILD_FROZENSET`] and [`BUILD_DICT`]; an
/// inlined consumer collected from a generator expression, when that runs no Python: every
/// item an immediate int or bool or a float, or every item an exact str (`sorted`); every item
/// such a number, an exact str or `None` (`set`, `frozenset`); every item an exact pair whose
/// key is one (`dict`). The new object, or `MISSING` with nothing pending (other items,
/// `MemoryError`): the trace exits and the interpreter runs the expression again.
pub const CONSUMER_BUILD: CallId = CallId(95);
/// A native definition's non-reentrant implementation, or `MISSING` before any effect.
pub const TRACE_NATIVE: CallId = CallId(96);
/// Equality of two exact byte sequences, or `MISSING` for other operands.
pub const BYTES_EQ: CallId = CallId(97);
/// Exact byte sequence addition (in-place when flagged), or `MISSING` before an effect.
pub const BYTES_ADD: CallId = CallId(98);
/// A checked native iterator step, or `MISSING` when the ordinary step is required.
pub const NEXT_FAST: CallId = CallId(99);
/// The type object returned by the single-argument `type(x)`.
pub const TYPE_OF: CallId = CallId(100);
/// A checked instance namespace probe: `MISSING` on absence, `UNBOUND` when not safe.
pub const ATTR_LOOKUP: CallId = CallId(101);
/// Replaces an existing instance attribute with no callbacks or allocation.
pub const ATTR_REPLACE: CallId = CallId(102);
/// Accesses a guarded trailing field, at its family's current content size.
pub const ATTR_FIELD: CallId = CallId(103);
/// Writes a guarded trailing field and records its write barrier.
pub const ATTR_FIELD_SET: CallId = CallId(104);
/// Uncontended native `with` entry: returns the bound exit or declines without acquiring.
pub const LOCK_ENTER: CallId = CallId(105);
/// An unsunk `NEWFUNC`: [`MAKE_FUNCTION`], but `MISSING` with no exception pending when an
/// allocation fails (the guard exits and the interpreter's `MAKE_FUNCTION` raises).
pub const NEW_FUNCTION: CallId = CallId(106);
/// `Context.run`'s entry for a `CONT_CONTEXT` frame (ADR 0121).
///
/// The context the callee (a
/// bound `Context.run`) enters made current, the previous one returned; `MISSING` with
/// nothing done when the callee is no `Context.run` of a context that is not entered.
pub const CONTEXT_ENTER: CallId = CallId(107);
/// `Context.run`'s exit at a `CONT_CONTEXT` frame's return: back to the given previous
/// context.
pub const CONTEXT_EXIT: CallId = CallId(108);
/// The coroutine an asyncio task step resumes (ADR 0121): `MISSING` unless calling `callee`
/// with the `CALL_EX` packs is a task step the native hooks take (`TaskStepHooks::probe`);
/// no effect.
pub const TASK_STEP_PROBE: CallId = CallId(109);
/// An asyncio task step's entry (`TaskStepHooks::probe`, then `enter`): the context current
/// before it, `MISSING` with nothing done when the probe declines, an error raised as the
/// native step would.
pub const TASK_STEP_ENTER: CallId = CallId(110);
/// An asyncio task step's end (`TaskStepHooks::finish`) when its coroutine yielded (`kind`
/// 0) or returned (1) `value`, with the context current before it: `None`, or an error.
pub const TASK_STEP_FINISH: CallId = CallId(111);
/// The search of `bisect_left` and `bisect_right` for a number ([`float::bisect`]).
///
/// `(sequence, item, right)`: an exact list or tuple whose probed items are exact floats or
/// immediate ints, the item as a float (an immediate int converts exactly), and an `I64` flag
/// (nonzero: `bisect_right`). The index, or `-1` (another sequence or item kind: the
/// interpreter decides). Reads only.
pub const BISECT_SCALAR: CallId = CallId(112);
/// `float::positive_power` for a half-integer exponent with the base in its range: the
/// correctly rounded power (ADR 0160).
pub const HALF_POW: CallId = CallId(113);
/// A C API definition's shared body (`NativeFn::Foreign`) called with the window
/// [`TRACE_NATIVE`] takes.
///
/// The body is a C function of any calling convention, or a C slot's wrapper, of a definition
/// without a trace body (`docs/design/jit-c-calls.md`). `MISSING` before any effect
/// when the callee is no such definition or the receiver does not fit; once the C function
/// ran, its result or `Value::ERR` with the exception pending (never `MISSING`). C code may run
/// Python and release the GIL: every effect.
pub const TRACE_FOREIGN: CallId = CallId(114);
/// 1 while no profile or trace function and no monitoring tool is active on the running
/// thread, else 0.
///
/// It is checked after a [`TRACE_FOREIGN`] call (whose C code may have run Python
/// that turned one on), whose exit then resumes after the call. Reads thread state only.
pub const TRACING_OFF: CallId = CallId(115);
/// A direct call of a C API method definition through the site the C API made for its
/// guarded callee (`objects::descr::ForeignDirect`, `docs/design/jit-c-calls.md` §2).
///
/// `(site, callee, a0, a1, a2)`: the site's address, the callee it was made for, and the
/// [`TRACE_NATIVE`] argument window (the receiver first for a method descriptor, whose type
/// the trace guards). `MISSING` before any effect while a profile or trace function or a
/// monitoring tool is active (as [`TRACE_FOREIGN`]); otherwise the C function runs and the
/// result is its result or `Value::ERR` with the exception pending. Every effect.
pub const TRACE_CDIRECT: CallId = CallId(116);
/// `JavaScript` `ToInt32` of a float (`vm::js_runtime::js_to_int32_f64`): the `i32` result
/// sign-extended to `i64` (`NaN` and infinities are 0). Pure.
pub const JS_TO_INT32: CallId = CallId(117);
/// `JavaScript` `%` on floats: the truncated (C `fmod`) remainder, `NaN` canonical. Pure.
pub const JS_FMOD: CallId = CallId(118);
/// `JavaScript` `**` on floats (`Math.pow`: `x ** NaN` is `NaN`, `x ** 0` is 1, `(±1) ** ±∞`
/// is `NaN`), `NaN` canonical. Pure.
pub const JS_POW: CallId = CallId(119);
/// `JavaScript` `ToString` of a primitive (`vm::js_runtime::js_to_string`).
///
/// Returns an exact `str`, or `Value::ERR` with the exception pending. Allocates and may
/// raise; the recorder calls it only for numbers, `BigInt`s, bools, `null` and `undefined`,
/// whose conversion runs no user code.
pub const JS_TO_STRING: CallId = CallId(120);
/// Allocate an exact Python bound method, or return `MISSING` to retry `LOAD_ATTR`.
pub const NEW_METHOD: CallId = CallId(121);
/// Sum of a unary integer map over an exact list or tuple, or `MISSING` before any effect.
pub const MAP_SUM: CallId = CallId(122);
/// Construct an exact dict from a native-stack window of ordered exact-str keys and values.
pub const ALLOC_DICT_FIELDS: CallId = CallId(123);
/// Callback-free list/tuple `index(item[, start[, stop]])`, or `MISSING` to retry. The
/// receiver may be an exact sequence or the bound `index` callable whose receiver to use.
pub const SEQ_INDEX: CallId = CallId(124);
/// An exact bytes slice followed by exact bytes concatenation, or `MISSING` to retry.
pub const BYTES_SLICE_ADD: CallId = CallId(125);
/// Fill an exact list slice with an immediate value, or return `MISSING` before effects.
pub const LIST_FILL_SLICE: CallId = CallId(126);
/// Repeat an exact list by a small integer, or return `MISSING` to retry.
pub const LIST_REPEAT: CallId = CallId(127);
/// Consume a compact string plan in a guarded builtin's direct sink.
pub const STR_PLAN_WRITE: CallId = CallId(128);
/// `Value::ERR` when the thread has an exception pending (`th.exc` is not `None`), else
/// `None`: after a typed native call that may run callbacks ([`typed`]), the `ERRCHK` that
/// raises out of the call an exception a callback left pending.
pub const EXC_PENDING: CallId = CallId(129);
/// Exact JS BigInt arithmetic or bitwise operation on two guarded BigInts.
pub const JS_BIGINT_BINARY: CallId = CallId(130);
/// Unsunk `NEWBIGINT`: a heap integer of type `class` (an address) holding 0 inline, whose
/// payload the trace stores next; `MISSING` (exception cleared) on failure.
pub const ALLOC_BIGINT: CallId = CallId(131);
/// `op a` (`op` a `JS_UNARY_*` selector: `-`, `~`, `++`, `--`) of a guarded JS BigInt: the
/// result, or `ERR` with the exception pending.
pub const JS_BIGINT_UNARY: CallId = CallId(132);
/// `a op b` (`op` is a JS comparison selector) of a BigInt and another BigInt, Number or boolean. Pure.
pub const JS_BIGINT_COMPARE: CallId = CallId(133);
/// Python's `str` ordering (`string::compare`, code-point order) of two exact strs: -1, 0 or
/// 1 as an `i64`, for the recorder to compare with 0. Pure.
pub const STR_COMPARE: CallId = CallId(134);
/// `JavaScript` `a op b` (`op` one of `JS_OP_LT`, `JS_OP_LE`, `JS_OP_GT`, `JS_OP_GE`) of two
/// exact strs through the runtime's own `IsLessThan` (`js_compare_lt`, UTF-16 code-unit
/// order): `True` or `False`. Pure.
pub const JS_STR_COMPARE: CallId = CallId(135);
/// `convert(a) == convert(b)` ([`STR_FOLD_BOTH`]) or `convert(a) == b` of two exact strs for
/// the [`STR_FOLD_UPPER`]/[`STR_FOLD_CASEFOLD`] conversion (`lower` without either), Python's
/// or, with [`STR_FOLD_JS`], `JavaScript`'s: `True`, `False`, `UNBOUND` (not two exact strs)
/// or `ERR`. Latin-1 operands compare unit by unit; others build the converted strs.
pub const STR_EQ_FOLD: CallId = CallId(136);
/// `text[start:stop] == other` of two exact strs without building the slice, the bounds
/// clamped by [`STR_SLICE_PY`] (ints or `None`), [`STR_SLICE_JS`] or [`STR_SUBSTRING_JS`]
/// (ints or `undefined`, a text of at most two-byte units): `True`, `False`, or `UNBOUND`
/// for other operands. Pure.
pub const STR_EQ_SLICE: CallId = CallId(137);

/// [`STR_EQ_FOLD`]'s flag for `upper`.
pub const STR_FOLD_UPPER: i64 = 1;
/// [`STR_EQ_FOLD`]'s flag for `casefold`.
pub const STR_FOLD_CASEFOLD: i64 = 2;
/// [`STR_EQ_FOLD`]'s flag converting the second operand too.
pub const STR_FOLD_BOTH: i64 = 4;
/// [`STR_EQ_FOLD`]'s flag for the `JavaScript` conversions.
pub const STR_FOLD_JS: i64 = 8;
/// [`STR_EQ_SLICE`] with Python's slice bounds.
pub const STR_SLICE_PY: i64 = 0;
/// [`STR_EQ_SLICE`] with `String.prototype.slice`'s bounds.
pub const STR_SLICE_JS: i64 = 1;
/// [`STR_EQ_SLICE`] with `String.prototype.substring`'s bounds.
pub const STR_SUBSTRING_JS: i64 = 2;
/// `text.replace(old, new)` through the `str.replace` descriptor for a fused split then join
/// (`[TH, replace, text, old, new, units]`): the result, or `MISSING` with nothing pending when
/// an operand is not an exact str, `old` is empty, `units` is set and an operand is wider than
/// Latin-1 (JavaScript's UTF-16 units), or the replace fails.
pub const STR_SPLIT_JOIN: CallId = CallId(138);
/// The UTF-8 encoded length of an exact str, or -1 when it holds a surrogate (or is not an
/// exact str). Reads only the immutable string.
pub const STR_UTF8_LEN: CallId = CallId(139);
/// A fresh empty closure cell, or `MISSING` to retry the bytecode on failure.
pub const ALLOC_CELL: CallId = CallId(140);
/// Creates a function with the supplied closure tuple in its parent's environment.
pub const CAPTURE_FUNCTION: CallId = CallId(141);
/// A guarded native definition's checked trace body, with a known receiver and positional
/// arity (at most two). Like `TRACE_NATIVE`, may decline before any visible effect.
pub const TRACE_NATIVE_DIRECT: CallId = CallId(142);
/// Fused truncating `(a*b)%m` on guarded JS BigInts, or `MISSING` to replay at `*`.
pub const JS_BIGINT_MULMOD: CallId = CallId(143);
/// The platform C math library's fused multiply-add. The recorder checks for a finite result.
pub const FMA: CallId = CallId(144);
/// Address of a supported native-endian word of the requested format (`[TH, receiver,
/// index, format, provider]`, the receiver class's [`buffer_provider`]), or null. Valid
/// only while the receiver is live and no call can invalidate the span.
pub const BUFFER_AT: CallId = CallId(145);
/// Live element count of a matching word buffer (`[TH, receiver, format, provider]`), or
/// zero when no index is valid.
pub const BUFFER_LEN: CallId = CallId(146);
/// The C library's `pow`: what `float.__pow__` computes for a positive finite base and a finite
/// exponent that is not a half-integer (the trace guards the base positive and the result
/// finite).
pub const POW: CallId = CallId(89);

/// [`SEQ_FOLD`]'s operations.
pub const SEQ_MIN: i64 = 0;
/// See [`SEQ_MIN`].
pub const SEQ_MAX: i64 = 1;
/// See [`SEQ_MIN`].
pub const SEQ_SUM: i64 = 2;

/// [`CONSUMER_BUILD`]'s results.
pub const BUILD_SORTED: i64 = 0;
/// See [`BUILD_SORTED`].
pub const BUILD_SET: i64 = 1;
/// See [`BUILD_SORTED`].
pub const BUILD_FROZENSET: i64 = 2;
/// See [`BUILD_SORTED`].
pub const BUILD_DICT: i64 = 3;

/// The most items a [`STR_PLAN`] plan holds.
pub const STR_PLAN_ITEMS: usize = 16;

/// The [`STR_BUILD`] flag for JavaScript's UTF-16 concatenation: a lone high surrogate
/// ending one part and a lone low surrogate starting the next form one code point.
pub const STR_BUILD_JS: i64 = 0x200;

/// The [`NEW_DIRECT`] flag for an exception class whose call only allocates.
pub const NEW_DIRECT_ALLOCATES: i64 = 0x100;

/// The comparisons [`NUM_COMPARE`] takes, by index.
pub const RICH_OPS: [RichOp; 6] = [
    RichOp::Lt,
    RichOp::Le,
    RichOp::Eq,
    RichOp::Ne,
    RichOp::Gt,
    RichOp::Ge,
];
/// Offers `item` to the native consumer feeding the generator `g` at its `YIELD`.
///
/// `vm::generator::feed_traced`: `True` when the sink took it (the generator continues at its
/// resume point with `None` sent), `False` when it stopped or declined (the trace exits and
/// the interpreter re-executes the `YIELD`). Never raises.
pub const FEED: CallId = CallId(36);

/// Every effect: the stepping entry and the generic slow paths may do anything.
const ANYTHING: Effects = Effects(
    Effects::ALLOC.0 | Effects::RAISE.0 | Effects::PYTHON.0 | Effects::STORE.0 | Effects::LOAD.0,
);
/// Allocates and may raise.
const ALLOC_RAISE: Effects = Effects(Effects::ALLOC.0 | Effects::RAISE.0);
/// A feed: runs the native sink (it may allocate) and writes the trace's memory (the sink's
/// state); never raises, never runs Python (a sink never does).
const FEED_EFFECTS: Effects = Effects(Effects::ALLOC.0 | Effects::STORE.0);
/// May raise and writes memory the trace can see.
const RAISE_STORE: Effects = Effects(Effects::RAISE.0 | Effects::STORE.0);
/// Allocates, may raise and writes memory the trace can see.
const ALLOC_RAISE_STORE: Effects = Effects(Effects::ALLOC.0 | Effects::RAISE.0 | Effects::STORE.0);

/// Shorthands for the argument lists.
const TH: ArgKind = ArgKind::Thread;
const VL: ArgKind = ArgKind::Val;
const FP: ArgKind = ArgKind::F64;

unsafe extern "C" {
    /// The platform C math library's `sin` (the one `math.sin` calls).
    safe fn sin(x: f64) -> f64;
    /// The platform C math library's `cos` (the one `math.cos` calls).
    safe fn cos(x: f64) -> f64;
    /// The platform C math library's `fma` (rounded once, also without hardware FMA).
    pub(crate) safe fn fma(x: f64, y: f64, z: f64) -> f64;
    /// The platform C math library's `pow` (the one `float.__pow__` calls outside ADR 0160).
    #[link_name = "pow"]
    safe fn libm_pow(x: f64, y: f64) -> f64;
}

/// [`HALF_POW`].
extern "C" fn half_pow(x: f64, y: f64) -> f64 {
    float::positive_power(x, y)
}

/// [`JS_TO_INT32`].
extern "C" fn js_to_int32(f: f64) -> i64 {
    i64::from(vm::js_runtime::js_to_int32_f64(f))
}

/// [`JS_FMOD`].
extern "C" fn js_fmod(a: f64, b: f64) -> f64 {
    Value::from_f64(a % b).as_f64()
}

/// [`JS_POW`].
extern "C" fn js_pow(a: f64, b: f64) -> f64 {
    // The interpreter's `**`, so every tier rounds alike.
    Value::from_f64(vm::js_runtime::js_pow(a, b)).as_f64()
}

/// [`JS_TO_STRING`].
///
/// # Safety
/// `th` is the running thread with the trace's state published; `v` is a number, a `BigInt`,
/// a bool, `None` or `undefined` (the trace guards its type), so no user code runs.
unsafe extern "C" fn js_to_string(th: *mut Thread, v: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    to_abi(vm::js_runtime::js_to_string(rt, v))
}

/// [`JS_BIGINT_BINARY`].
///
/// # Safety
/// `th` is the running thread with the trace's state published; `a` and `b` are live JS
/// BigInts (type guarded), and `op` is the index in `BinOp::ALL` of
/// `js_runtime::js_bigint_binop`'s operator.
unsafe extern "C" fn js_bigint_binary(th: *mut Thread, a: Value, b: Value, op: u32) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    // SAFETY: the recorder guarded both inputs.
    to_abi(unsafe { vm::js_runtime::js_bigint_binary(rt, BinOp::ALL[op as usize], a, b) })
}

/// [`JS_BIGINT_MULMOD`].
///
/// # Safety
/// The trace supplies three live JS BigInts, with `th` published.
unsafe extern "C" fn js_bigint_mulmod(th: *mut Thread, a: Value, b: Value, m: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    match objects::numeric::js_product_remainder::<false>(rt, a, b, m) {
        Some(result) => allocated(rt, result),
        None => Value::MISSING.to_bits(),
    }
}

/// [`JS_BIGINT_UNARY`].
///
/// # Safety
/// `th` is the running thread with the trace's state published; `a` is a live JS BigInt and
/// `op` a `JS_UNARY_*` selector the BigInt lowering emits (no user code runs).
unsafe extern "C" fn js_bigint_unary(th: *mut Thread, a: Value, op: u32) -> u64 {
    // SAFETY: caller contract.
    let vm = unsafe { VmThread::from_thread(th) };
    to_abi(vm::js_runtime::js_unary_slow(vm, op, a))
}

/// [`JS_BIGINT_COMPARE`].
extern "C" fn js_bigint_compare(a: Value, b: Value, op: u32) -> u64 {
    vm::js_runtime::js_bigint_compare(op, a, b)
        .map_or(Value::UNBOUND, Value::from_bool)
        .to_bits()
}

/// [`STR_COMPARE`]. Reads only the immutable strs the recorder guarded exact.
extern "C" fn str_compare(a: Value, b: Value) -> i64 {
    match (Gc::<Str>::downcast(a), Gc::<Str>::downcast(b)) {
        (Some(x), Some(y)) => string::compare(x, y) as i64,
        _ => 0,
    }
}

/// [`JS_STR_COMPARE`]: `>` and `<=` swap the operands of `IsLessThan` as the interpreter's
/// `js_binop_slow` does; `<=` and `>=` negate it.
///
/// # Safety
/// `th` is the running thread; `a` and `b` are exact strs (no conversion runs user code).
unsafe extern "C" fn js_str_compare(th: *mut Thread, a: Value, b: Value, op: i64) -> u64 {
    use compiler::opflags::{JS_OP_GT, JS_OP_LE, JS_OP_LT};
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    let op = u32::try_from(op).unwrap_or(u32::MAX);
    let (x, y, negated) = match op {
        JS_OP_LT => (a, b, false),
        JS_OP_GT => (b, a, false),
        JS_OP_LE => (b, a, true),
        _ => (a, b, true),
    };
    match vm::js_runtime::js_compare_lt(rt, x, y) {
        Ok(Some(less)) => Value::from_bool(less != negated),
        _ => Value::UNBOUND,
    }
    .to_bits()
}

/// [`STR_EQ_FOLD`].
///
/// # Safety
/// `th` is the running thread with the trace's state published; the values are live.
unsafe extern "C" fn str_eq_fold(th: *mut Thread, a: Value, b: Value, mode: i64) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    let (Some(x), Some(y)) = (Gc::<Str>::exact(a), Gc::<Str>::exact(b)) else {
        return Value::UNBOUND.to_bits();
    };
    let map = if mode & STR_FOLD_UPPER != 0 {
        string::CaseMap::Upper
    } else if mode & STR_FOLD_CASEFOLD != 0 {
        string::CaseMap::Fold
    } else {
        string::CaseMap::Lower
    };
    let both = mode & STR_FOLD_BOTH != 0;
    if mode & STR_FOLD_JS == 0 {
        return to_abi(string::case_eq(rt, x, y, map, both).map(Value::from_bool));
    }
    if let Some(equal) = string::latin1_case_eq(x, y, map, both) {
        return Value::from_bool(equal).to_bits();
    }
    let leaf = if map == string::CaseMap::Upper {
        vm::js_runtime::JsLeaf::StringUpper
    } else {
        vm::js_runtime::JsLeaf::StringLower
    };
    let undefined = Value::UNDEFINED;
    let converted = match leaf.run(rt, a, undefined, undefined) {
        Ok(value) => value,
        Err(error) => return to_abi(Err(error)),
    };
    let other = if both {
        objects::runtime::try_rooted(rt, 1, |rt, roots| {
            roots.set(0, converted);
            leaf.run(rt, b, undefined, undefined)
        })
    } else {
        Ok(b)
    };
    to_abi(other.map(|other| {
        Value::from_bool(match (Gc::<Str>::exact(converted), Gc::<Str>::exact(other)) {
            (Some(x), Some(y)) => string::eq(x, y),
            _ => false,
        })
    }))
}

/// [`STR_EQ_SLICE`]. Reads only the immutable strs.
extern "C" fn str_eq_slice(text: Value, start: Value, stop: Value, other: Value, mode: i64) -> u64 {
    let (Some(text), Some(other)) = (Gc::<Str>::exact(text), Gc::<Str>::exact(other)) else {
        return Value::UNBOUND.to_bits();
    };
    let len = string::len(text);
    let (lo, hi) = if mode == STR_SLICE_PY {
        if !list::unit_part(start) || !list::unit_part(stop) {
            return Value::UNBOUND.to_bits();
        }
        let (lo, count) = list::unit_bounds(start, stop, len);
        (lo, lo + count)
    } else {
        // Without astral code points, UTF-16 indices are code-point indices.
        let part = |value: Value| value.is_int() || value.is_undefined();
        if string::unit_width(text) > 2 || !part(start) || !part(stop) {
            return Value::UNBOUND.to_bits();
        }
        let signed = i64::try_from(len).unwrap_or(i64::MAX);
        let index = |value: Value, default: i64| {
            if value.is_undefined() {
                return default;
            }
            let n = value.as_int();
            let n = if n < 0 && mode == STR_SLICE_JS { n.saturating_add(signed) } else { n };
            n.clamp(0, signed)
        };
        let (a, b) = (index(start, 0), index(stop, signed));
        let (lo, hi) = if mode == STR_SLICE_JS { (a, b.max(a)) } else { (a.min(b), a.max(b)) };
        (lo as usize, hi as usize)
    };
    Value::from_bool(string::slice_eq(text, lo, hi, other)).to_bits()
}

/// The common Python and VM helpers in ABI order.
fn core_helpers() -> [CallInfo; CORE_COUNT] {
    let entry = |name: &'static str,
                 addr: usize,
                 args: &'static [ArgKind],
                 ret: IrType,
                 effects: Effects| CallInfo {
        name,
        addr,
        args,
        ret,
        effects,
        result: RetAbi::Exact,
    };
    [
        entry(
            "step",
            vm::jit_api::x2_jit_step as *const () as usize,
            &[TH, ArgKind::Ptr, ArgKind::Ptr],
            IrType::VAL,
            ANYTHING,
        ),
        entry(
            "barrier",
            barrier as *const () as usize,
            &[TH, ArgKind::Ptr],
            IrType::NIL,
            Effects::PURE,
        ),
        entry(
            "flt_floordiv",
            flt_floordiv as *const () as usize,
            &[TH, FP, FP],
            IrType::FLT,
            Effects::PURE,
        ),
        entry(
            "flt_mod",
            flt_mod as *const () as usize,
            &[TH, FP, FP],
            IrType::FLT,
            Effects::PURE,
        ),
        entry(
            "flt_pow",
            flt_pow as *const () as usize,
            &[TH, FP, FP],
            IrType::VAL,
            ALLOC_RAISE,
        ),
        entry(
            "sin",
            sin as *const () as usize,
            &[FP],
            IrType::FLT,
            Effects::PURE,
        ),
        entry(
            "cos",
            cos as *const () as usize,
            &[FP],
            IrType::FLT,
            Effects::PURE,
        ),
        entry(
            "dict_get",
            dict_get as *const () as usize,
            &[TH, VL, VL],
            IrType::VAL,
            Effects::LOAD,
        ),
        entry(
            "dict_set",
            dict_set::<false> as *const () as usize,
            &[TH, VL, VL, VL],
            IrType::VAL,
            ALLOC_RAISE_STORE.with(Effects::STORE_DICT),
        ),
        entry(
            "range_new",
            range_new as *const () as usize,
            &[TH, VL, VL, VL],
            IrType::VAL,
            Effects::ALLOC,
        ),
        entry(
            "num_binary",
            num_binary as *const () as usize,
            &[TH, VL, VL, ArgKind::I32],
            IrType::VAL,
            ALLOC_RAISE,
        ),
        entry(
            "alloc_tuple",
            alloc_tuple as *const () as usize,
            &[TH, ArgKind::I64],
            IrType::VAL,
            Effects::ALLOC,
        ),
        entry(
            "list_append",
            list_append as *const () as usize,
            &[TH, VL, VL],
            IrType::VAL,
            ALLOC_RAISE_STORE.with(Effects::STORE_LIST),
        ),
        entry(
            "getattr",
            getattr as *const () as usize,
            &[TH, VL, VL],
            IrType::VAL,
            ANYTHING,
        ),
        entry(
            "setattr",
            setattr as *const () as usize,
            &[TH, VL, VL, VL],
            IrType::VAL,
            ANYTHING,
        ),
        entry(
            "getitem",
            getitem as *const () as usize,
            &[TH, VL, VL],
            IrType::VAL,
            ANYTHING,
        ),
        entry(
            "setitem",
            setitem as *const () as usize,
            &[TH, VL, VL, VL],
            IrType::VAL,
            ANYTHING,
        ),
        entry(
            "iter_next",
            iter_next as *const () as usize,
            &[TH, VL],
            IrType::VAL,
            ANYTHING,
        ),
        entry(
            "call",
            call_value as *const () as usize,
            &[TH, VL, ArgKind::Ptr, ArgKind::I64, VL],
            IrType::VAL,
            ANYTHING,
        ),
        entry(
            "set_add",
            set_add as *const () as usize,
            &[TH, VL, VL],
            IrType::VAL,
            ALLOC_RAISE_STORE,
        ),
        entry(
            "dict_del",
            dict_del as *const () as usize,
            &[TH, VL, VL],
            IrType::VAL,
            RAISE_STORE.with(Effects::STORE_DICT),
        ),
        entry(
            "contains",
            contains as *const () as usize,
            &[TH, VL, VL],
            IrType::VAL,
            Effects::LOAD,
        ),
        entry(
            "str_concat",
            str_concat as *const () as usize,
            &[TH, VL, VL],
            IrType::VAL,
            ALLOC_RAISE,
        ),
        entry(
            "format",
            format_value as *const () as usize,
            &[TH, VL, VL, ArgKind::I32],
            IrType::VAL,
            ALLOC_RAISE,
        ),
        entry(
            "iter_next_leaf",
            iter_next_leaf as *const () as usize,
            &[TH, VL],
            IrType::VAL,
            ALLOC_RAISE_STORE,
        ),
        entry(
            "alloc_list",
            alloc_list as *const () as usize,
            &[TH, ArgKind::I64],
            IrType::VAL,
            Effects::ALLOC,
        ),
        entry(
            "alloc_object",
            alloc_object as *const () as usize,
            &[TH, ArgKind::Ptr, ArgKind::I64],
            IrType::VAL,
            Effects::ALLOC,
        ),
        entry(
            "call_python",
            call_python as *const () as usize,
            &[TH, VL, ArgKind::I64, VL, VL, VL],
            IrType::VAL,
            ANYTHING,
        ),
        entry(
            "call_python_args",
            call_python_args as *const () as usize,
            &[TH, VL, VL, VL],
            IrType::VAL,
            ANYTHING,
        ),
        entry(
            "str_item",
            str_item as *const () as usize,
            &[TH, VL, VL],
            IrType::VAL,
            Effects::PURE,
        ),
        entry(
            "ord",
            ord as *const () as usize,
            &[VL],
            IrType::VAL,
            Effects::PURE,
        ),
        entry(
            "set_contains",
            set_contains as *const () as usize,
            &[TH, VL, VL],
            IrType::VAL,
            // The set's table and the keys' immutable contents only (`set::contains_known`).
            Effects::LOAD.with(Effects::LOAD_SET),
        ),
        entry(
            "str_join",
            str_join as *const () as usize,
            &[TH, VL, VL],
            IrType::VAL,
            ALLOC_RAISE,
        ),
        entry(
            "str_mod",
            str_mod as *const () as usize,
            &[TH, VL, VL],
            IrType::VAL,
            ALLOC_RAISE,
        ),
        entry(
            "gen_next",
            iter_next as *const () as usize,
            &[TH, VL],
            IrType::VAL,
            ANYTHING,
        ),
        entry(
            "dict_lookup",
            dict_lookup as *const () as usize,
            &[TH, VL, VL],
            IrType::VAL,
            Effects::LOAD,
        ),
        entry(
            "feed",
            feed as *const () as usize,
            &[TH, VL, VL],
            IrType::VAL,
            FEED_EFFECTS,
        ),
        entry(
            "new_builtin",
            new_builtin as *const () as usize,
            &[TH, VL, ArgKind::I64, VL, VL],
            IrType::VAL,
            ALLOC_RAISE,
        ),
        entry(
            "str_eq",
            str_eq as *const () as usize,
            &[VL, VL],
            IrType::VAL,
            Effects::PURE,
        ),
        entry(
            "str_next",
            str_next as *const () as usize,
            &[TH, VL],
            IrType::VAL,
            Effects(Effects::LOAD.0 | Effects::STORE.0),
        ),
        entry(
            "new_iter",
            new_iter as *const () as usize,
            &[TH, VL],
            IrType::VAL,
            Effects::ALLOC,
        ),
        entry(
            "container_next",
            container_next as *const () as usize,
            &[TH, VL],
            IrType::VAL,
            ALLOC_RAISE_STORE,
        ),
        entry(
            "new_dict",
            new_dict as *const () as usize,
            &[TH],
            IrType::VAL,
            ALLOC_RAISE,
        ),
        entry(
            "slice_get",
            slice_get as *const () as usize,
            &[TH, VL, VL, VL, VL],
            IrType::VAL,
            ALLOC_RAISE,
        ),
        entry(
            "list_set_slice",
            list_set_slice as *const () as usize,
            &[TH, VL, VL, VL, VL, VL],
            IrType::VAL,
            ALLOC_RAISE_STORE,
        ),
        entry(
            "new_slice",
            new_slice as *const () as usize,
            &[TH, VL, VL, VL],
            IrType::VAL,
            ALLOC_RAISE,
        ),
        entry(
            "item_slice",
            item_slice as *const () as usize,
            &[TH, VL, VL],
            IrType::VAL,
            ALLOC_RAISE,
        ),
        entry(
            "native_method",
            native_method as *const () as usize,
            &[TH, VL, VL, VL, VL, VL],
            IrType::VAL,
            Effects(ALLOC_RAISE_STORE.0 | Effects::LOAD.0),
        ),
        entry(
            "make_function",
            make_function as *const () as usize,
            &[TH, VL, ArgKind::I64, VL, VL, VL],
            IrType::VAL,
            ALLOC_RAISE,
        ),
        entry(
            "global_lookup",
            global_lookup as *const () as usize,
            &[VL, VL, VL],
            IrType::VAL,
            Effects::LOAD.with(Effects::LOAD_DICT),
        ),
        entry(
            "set_remove",
            set_remove as *const () as usize,
            &[TH, VL, VL, ArgKind::I64],
            IrType::VAL,
            Effects::STORE,
        ),
        entry(
            "slice_rev",
            slice_rev as *const () as usize,
            &[TH, VL, VL, VL],
            IrType::VAL,
            ALLOC_RAISE,
        ),
        entry(
            "list_reverse_range",
            list_reverse_range as *const () as usize,
            &[TH, VL, VL, VL],
            IrType::VAL,
            Effects(Effects::LOAD.0 | Effects::STORE.0),
        ),
        entry(
            "slice_rev_by",
            slice_rev_by as *const () as usize,
            &[TH, VL, VL],
            IrType::VAL,
            ALLOC_RAISE,
        ),
        entry(
            "num_arith",
            num_arith as *const () as usize,
            &[TH, VL, VL, ArgKind::I32],
            IrType::VAL,
            ALLOC_RAISE,
        ),
        entry(
            "num_compare",
            num_compare as *const () as usize,
            &[VL, VL, ArgKind::I32],
            IrType::VAL,
            Effects::PURE,
        ),
        entry(
            "box_wide",
            box_wide as *const () as usize,
            &[TH, ArgKind::I64],
            IrType::VAL,
            Effects::ALLOC,
        ),
        entry(
            "exc_swap",
            exc_swap as *const () as usize,
            &[TH, VL],
            IrType::VAL,
            Effects(Effects::LOAD.0 | Effects::STORE.0),
        ),
        entry(
            "exc_set",
            exc_set as *const () as usize,
            &[TH, VL],
            IrType::VAL,
            Effects::STORE,
        ),
        entry(
            "raise_caught",
            raise_caught as *const () as usize,
            &[TH, VL, VL, VL],
            IrType::VAL,
            Effects(Effects::ALLOC.0 | Effects::LOAD.0 | Effects::STORE.0),
        ),
        entry(
            "raised_by",
            raised_by as *const () as usize,
            &[TH, ArgKind::I64, VL, VL],
            IrType::VAL,
            Effects(Effects::ALLOC.0 | Effects::LOAD.0 | Effects::STORE.0),
        ),
        entry(
            "str_build",
            str_build as *const () as usize,
            &[TH, ArgKind::I64, VL, VL, VL, VL],
            IrType::VAL,
            ALLOC_RAISE,
        ),
        entry(
            "str_join_items",
            str_join_items as *const () as usize,
            &[TH, VL, ArgKind::I64, VL, VL, VL],
            IrType::VAL,
            ALLOC_RAISE,
        ),
        entry(
            "raise_through",
            raise_through as *const () as usize,
            &[TH, VL, VL, VL],
            IrType::VAL,
            Effects(Effects::ALLOC.0 | Effects::LOAD.0 | Effects::STORE.0),
        ),
        entry(
            "new_direct",
            new_direct as *const () as usize,
            &[TH, VL, ArgKind::I64, VL, VL],
            IrType::VAL,
            ALLOC_RAISE,
        ),
        entry(
            "getset_get",
            getset_get as *const () as usize,
            &[TH, VL, VL],
            IrType::VAL,
            Effects(ALLOC_RAISE.0 | Effects::LOAD.0),
        ),
        entry(
            "dict_merge_str",
            dict_merge_str as *const () as usize,
            &[TH, VL, VL],
            IrType::VAL,
            Effects(ALLOC_RAISE_STORE.0 | Effects::LOAD.0),
        ),
        entry(
            "list_extend",
            list_extend as *const () as usize,
            &[TH, VL, VL],
            IrType::VAL,
            Effects(ALLOC_RAISE_STORE.0 | Effects::LOAD.0),
        ),
        entry(
            "format_spec",
            format_spec as *const () as usize,
            &[TH, VL, ArgKind::I64],
            IrType::VAL,
            ALLOC_RAISE,
        ),
        entry(
            "str_plan",
            str_plan as *const () as usize,
            &[TH, VL, VL, VL, VL, VL],
            IrType::VAL,
            ALLOC_RAISE,
        ),
        entry(
            "feed_float_sum",
            feed_float_sum as *const () as usize,
            &[VL],
            IrType::PTR,
            Effects::PURE,
        ),
        entry(
            "gen_new",
            gen_new as *const () as usize,
            &[TH, VL, ArgKind::I64],
            IrType::VAL,
            Effects::ALLOC,
        ),
        entry(
            "gen_push",
            gen_push as *const () as usize,
            &[TH, ArgKind::Ptr, VL, ArgKind::Ptr, ArgKind::I64],
            IrType::PTR,
            Effects::STORE,
        ),
        entry(
            "gen_retire",
            gen_retire as *const () as usize,
            &[TH, VL],
            IrType::NIL,
            Effects::STORE,
        ),
        entry(
            "unbox_wide",
            unbox_wide as *const () as usize,
            &[VL],
            IrType::I64,
            Effects::PURE,
        ),
        entry(
            "list_concat",
            list_concat as *const () as usize,
            &[TH, VL, VL],
            IrType::VAL,
            ALLOC_RAISE,
        ),
        entry(
            "feed_int_sum",
            feed_int_sum as *const () as usize,
            &[VL],
            IrType::PTR,
            Effects::PURE,
        ),
        entry(
            "str_split_count",
            str_split_count as *const () as usize,
            &[VL, ArgKind::I64],
            IrType::I64,
            Effects::PURE,
        ),
        entry(
            "str_plan_len",
            str_plan_len as *const () as usize,
            &[TH, VL, VL, VL, VL, VL],
            IrType::I64,
            Effects::LOAD,
        ),
        entry(
            "list_items_match",
            list_items_match as *const () as usize,
            &[VL, VL],
            IrType::I64,
            Effects::LOAD,
        ),
        entry(
            "str_copy",
            str_copy as *const () as usize,
            &[TH, VL],
            IrType::VAL,
            Effects::ALLOC,
        ),
        entry(
            "alloc_compact_dict",
            alloc_compact_dict as *const () as usize,
            &[TH, VL],
            IrType::VAL,
            Effects::ALLOC,
        ),
        entry(
            "gen_withdraw",
            gen_withdraw as *const () as usize,
            &[TH, VL],
            IrType::NIL,
            Effects::STORE,
        ),
        entry(
            "seq_fold",
            seq_fold as *const () as usize,
            &[VL, ArgKind::I64],
            IrType::VAL,
            Effects::LOAD,
        ),
        entry(
            "list_barrier",
            list_barrier as *const () as usize,
            &[TH, ArgKind::Ptr, ArgKind::I64],
            IrType::NIL,
            Effects::STORE,
        ),
        entry(
            "dict_barrier",
            dict_barrier as *const () as usize,
            &[TH, ArgKind::Ptr, ArgKind::I64],
            IrType::NIL,
            Effects::STORE,
        ),
        entry(
            "dict_iter_next",
            dict_iter_next as *const () as usize,
            &[VL, ArgKind::I64],
            IrType::PTR,
            Effects::STORE.with(Effects::STORE_ITER),
        ),
        entry(
            "await_iter",
            await_iter as *const () as usize,
            &[TH, VL],
            IrType::VAL,
            ALLOC_RAISE,
        ),
        entry(
            "native_send_ready",
            native_send_ready as *const () as usize,
            &[TH, VL],
            IrType::VAL,
            RAISE_STORE,
        ),
        entry(
            "pow",
            libm_pow as *const () as usize,
            &[FP, FP],
            IrType::FLT,
            Effects::PURE,
        ),
        entry(
            "agen_hooks",
            agen_hooks as *const () as usize,
            &[TH, VL],
            IrType::VAL,
            ANYTHING,
        ),
        entry(
            "agen_exhausted",
            agen_exhausted as *const () as usize,
            &[TH, VL],
            IrType::VAL,
            ALLOC_RAISE_STORE,
        ),
        entry(
            "gen_register",
            gen_register as *const () as usize,
            &[TH, VL],
            IrType::NIL,
            Effects::STORE,
        ),
        entry(
            "await_ready",
            await_ready as *const () as usize,
            &[TH, VL],
            IrType::VAL,
            Effects::STORE,
        ),
        entry(
            "range_iter",
            range_iter as *const () as usize,
            &[TH, VL, VL, VL],
            IrType::VAL,
            Effects::ALLOC,
        ),
        entry(
            "consumer_build",
            consumer_build as *const () as usize,
            &[TH, ArgKind::I64, VL],
            IrType::VAL,
            Effects::ALLOC,
        ),
        entry(
            "trace_native",
            trace_native as *const () as usize,
            &[TH, VL, VL, VL, VL, VL],
            IrType::VAL,
            ALLOC_RAISE_STORE,
        ),
        entry(
            "bytes_eq",
            bytes_eq as *const () as usize,
            &[TH, VL, VL],
            IrType::VAL,
            Effects::LOAD,
        ),
        entry(
            "bytes_add",
            bytes_add as *const () as usize,
            &[TH, VL, VL, ArgKind::I64],
            IrType::VAL,
            ALLOC_RAISE_STORE,
        ),
        entry(
            "next_fast",
            next_fast as *const () as usize,
            &[TH, VL],
            IrType::VAL,
            ALLOC_RAISE_STORE.with(Effects::STORE_ITER),
        ),
        entry(
            "type_of",
            type_of as *const () as usize,
            &[TH, VL],
            IrType::VAL,
            Effects::LOAD,
        ),
        entry(
            "attr_lookup",
            attr_lookup as *const () as usize,
            &[TH, VL, VL],
            IrType::VAL,
            Effects::LOAD,
        ),
        entry(
            "attr_replace",
            attr_replace as *const () as usize,
            &[TH, VL, VL, VL],
            IrType::VAL,
            Effects::STORE,
        ),
        entry(
            "attr_field",
            attr_field as *const () as usize,
            &[TH, VL, ArgKind::I64],
            IrType::VAL,
            Effects::LOAD,
        ),
        entry(
            "attr_field_set",
            attr_field_set as *const () as usize,
            &[TH, VL, ArgKind::I64, VL],
            IrType::VAL,
            Effects::STORE,
        ),
        entry(
            "lock_enter",
            lock_enter as *const () as usize,
            &[TH, VL],
            IrType::VAL,
            ALLOC_RAISE_STORE,
        ),
        entry(
            "new_function",
            new_function as *const () as usize,
            &[TH, VL, ArgKind::I64, VL, VL, VL],
            IrType::VAL,
            Effects::ALLOC,
        ),
        entry(
            "context_enter",
            context_enter as *const () as usize,
            &[TH, VL],
            IrType::VAL,
            Effects::STORE,
        ),
        entry(
            "context_exit",
            context_exit as *const () as usize,
            &[TH, VL],
            IrType::NIL,
            Effects::STORE,
        ),
        entry(
            "task_step_probe",
            task_step_probe as *const () as usize,
            &[TH, VL, VL, VL],
            IrType::VAL,
            Effects::LOAD,
        ),
        entry(
            "task_step_enter",
            task_step_enter as *const () as usize,
            &[TH, VL, VL, VL],
            IrType::VAL,
            Effects(ALLOC_RAISE_STORE.0 | Effects::LOAD.0),
        ),
        entry(
            "task_step_finish",
            task_step_finish as *const () as usize,
            &[TH, VL, VL, ArgKind::I64],
            IrType::VAL,
            ANYTHING,
        ),
        entry(
            "bisect_scalar",
            bisect_scalar as *const () as usize,
            &[VL, FP, ArgKind::I64],
            IrType::I64,
            Effects::LOAD,
        ),
        entry(
            "half_pow",
            half_pow as *const () as usize,
            &[FP, FP],
            IrType::FLT,
            Effects::PURE,
        ),
        entry(
            "trace_foreign",
            trace_foreign as *const () as usize,
            &[TH, VL, VL, VL, VL, VL],
            IrType::VAL,
            ANYTHING,
        ),
        entry(
            "tracing_off",
            tracing_off as *const () as usize,
            &[TH],
            IrType::I64,
            Effects::LOAD,
        ),
        entry(
            "trace_cdirect",
            trace_cdirect as *const () as usize,
            &[TH, ArgKind::Ptr, VL, VL, VL, VL],
            IrType::VAL,
            ANYTHING,
        ),
        entry(
            "js_to_int32",
            js_to_int32 as *const () as usize,
            &[FP],
            IrType::I64,
            Effects::PURE,
        ),
        entry(
            "js_fmod",
            js_fmod as *const () as usize,
            &[FP, FP],
            IrType::FLT,
            Effects::PURE,
        ),
        entry(
            "js_pow",
            js_pow as *const () as usize,
            &[FP, FP],
            IrType::FLT,
            Effects::PURE,
        ),
        entry(
            "js_to_string",
            js_to_string as *const () as usize,
            &[TH, VL],
            IrType::VAL,
            ALLOC_RAISE,
        ),
        entry(
            "new_method",
            new_method as *const () as usize,
            &[TH, VL, VL],
            IrType::VAL,
            Effects::ALLOC,
        ),
        entry(
            "map_sum",
            map_sum::run as *const () as usize,
            &[TH, VL, ArgKind::I64, ArgKind::I64],
            IrType::VAL,
            Effects::LOAD,
        ),
        entry(
            "alloc_dict_fields",
            alloc_dict_fields as *const () as usize,
            &[TH, ArgKind::Ptr, ArgKind::I64],
            IrType::VAL,
            Effects::ALLOC,
        ),
        entry(
            "seq_index",
            seq_index as *const () as usize,
            &[VL, VL, VL, VL],
            IrType::VAL,
            Effects::LOAD,
        ),
        entry(
            "bytes_slice_add",
            bytes_slice_add as *const () as usize,
            &[TH, VL, VL, VL, VL, VL],
            IrType::VAL,
            ALLOC_RAISE,
        ),
        entry(
            "list_fill_slice",
            list_fill_slice as *const () as usize,
            &[VL, VL, VL, VL, VL, VL],
            IrType::VAL,
            Effects(Effects::LOAD.0 | Effects::STORE.0),
        ),
        entry(
            "list_repeat",
            list_repeat as *const () as usize,
            &[TH, VL, VL],
            IrType::VAL,
            Effects::ALLOC,
        ),
        entry(
            "str_plan_write",
            str_plan_write as *const () as usize,
            &[TH, VL, VL, VL, VL, VL],
            IrType::VAL,
            ALLOC_RAISE_STORE,
        ),        entry(
            "exc_pending",
            typed::exc_pending as *const () as usize,
            &[TH],
            IrType::VAL,
            Effects::LOAD.with(Effects::RAISE),
        ),
        entry(
            "js_bigint_binary",
            js_bigint_binary as *const () as usize,
            &[TH, VL, VL, ArgKind::I32],
            IrType::VAL,
            ALLOC_RAISE,
        ),
        entry(
            "alloc_bigint",
            alloc_bigint as *const () as usize,
            &[TH, ArgKind::Ptr],
            IrType::VAL,
            Effects::ALLOC,
        ),
        entry(
            "js_bigint_unary",
            js_bigint_unary as *const () as usize,
            &[TH, VL, ArgKind::I32],
            IrType::VAL,
            ALLOC_RAISE,
        ),
        entry(
            "js_bigint_compare",
            js_bigint_compare as *const () as usize,
            &[VL, VL, ArgKind::I32],
            IrType::VAL,
            Effects::PURE,
        ),
        entry(
            "str_compare",
            str_compare as *const () as usize,
            &[VL, VL],
            IrType::I64,
            Effects::PURE,
        ),
        entry(
            "js_str_compare",
            js_str_compare as *const () as usize,
            &[TH, VL, VL, ArgKind::I64],
            IrType::VAL,
            Effects::PURE,
        ),
        entry(
            "str_eq_fold",
            str_eq_fold as *const () as usize,
            &[TH, VL, VL, ArgKind::I64],
            IrType::VAL,
            ALLOC_RAISE,
        ),
        entry(
            "str_eq_slice",
            str_eq_slice as *const () as usize,
            &[VL, VL, VL, VL, ArgKind::I64],
            IrType::VAL,
            Effects::PURE,
        ),
        entry(
            "str_split_join",
            str_split_join as *const () as usize,
            &[TH, VL, VL, VL, VL, ArgKind::I64],
            IrType::VAL,
            Effects::ALLOC,
        ),
        entry(
            "str_utf8_len",
            str_utf8_len as *const () as usize,
            &[VL],
            IrType::I64,
            Effects::PURE,
        ),
        entry("alloc_cell", alloc_cell as *const () as usize, &[TH], IrType::VAL, Effects::ALLOC),
        entry("capture_function", capture_function as *const () as usize, &[TH, VL, VL, VL], IrType::VAL, Effects::ALLOC),
        entry(
            "trace_native_direct",
            trace_native_direct as *const () as usize,
            &[TH, ArgKind::Ptr, VL, ArgKind::I64, VL, VL],
            IrType::VAL,
            ALLOC_RAISE_STORE,
        ),
        entry("js_bigint_mulmod", js_bigint_mulmod as *const () as usize, &[TH, VL, VL, VL], IrType::VAL, Effects::ALLOC),
        entry("fma", fma as *const () as usize, &[FP, FP, FP], IrType::FLT, Effects::PURE),
        entry(
            "buffer_at", buffer_at as *const () as usize,
            &[TH, VL, ArgKind::I64, ArgKind::I64, ArgKind::Ptr], IrType::PTR, Effects::LOAD,
        ),
        entry(
            "buffer_len", buffer_len as *const () as usize,
            &[TH, VL, ArgKind::I64, ArgKind::Ptr], IrType::I64, Effects::LOAD,
        ),
    ]
}

/// The call table is built once per process, without holes or a per-call family dispatch:
/// the static helpers, then the typed native entries registered while recording
/// ([`typed::CallTable`]).
static TABLE: LazyLock<typed::CallTable> = LazyLock::new(|| {
    let rows = core_helpers()
        .into_iter()
        .chain(constructors::rows())
        .chain(members::rows())
        .chain(natives::rows())
        .chain(shapes::rows())
        .chain(bigint::rows());
    let table = typed::CallTable::new(rows);
    assert_eq!(table.len(), HELPER_COUNT, "native helper table length");
    table
});

/// The whole call table, indexed by [`CallId`] (what `ir::verify::verify` and the backend
/// take): every static helper and every typed native entry registered so far. A slice taken
/// earlier stays valid and only lacks the entries registered after it.
pub fn table() -> &'static [CallInfo] {
    TABLE.rows()
}

/// Whether `id` is a typed native entry's row ([`typed::native`]) rather than a static
/// helper's.
pub fn is_native(id: CallId) -> bool {
    usize::from(id.0) >= HELPER_COUNT
}

/// The static helper named `name`: what a dump's `call:name` reads back as. `None` for a
/// typed native entry's name (those may repeat, and their ids are assigned at run time).
pub fn static_id(name: &str) -> Option<CallId> {
    table()[..HELPER_COUNT]
        .iter()
        .position(|info| info.name == name)
        .and_then(|id| u16::try_from(id).ok())
        .map(CallId)
}

/// The table entry of `id`.
///
/// # Panics
/// When `id` is not one of this module's constants (a recorder bug).
pub fn info(id: CallId) -> &'static CallInfo {
    &table()[usize::from(id.0)]
}

/// The recorder's `IrBuf` result as a recording result: a full buffer stops the recording.
pub fn ir_ok<T>(result: Result<T, IrError>) -> RecResult<T> {
    match result {
        Ok(value) => Ok(value),
        Err(IrError::TooManyInstructions) => Err(Abort("trace too long")),
        Err(IrError::TooManyConstants) => Err(Abort("too many trace constants")),
        Err(IrError::SnapshotTooLarge) => Err(Abort("snapshot too large")),
    }
}

/// A native instruction that publishes the physical frame and may collect. CALLG
/// synchronizes separately; non-publishing leaves may share an opcode with callbacks.
pub(crate) fn collecting_publication(ins: crate::ir::IrIns) -> bool {
    if ins.op().is_call() {
        table()[usize::from(ins.op2)].effects.publishes()
    } else {
        ins.op().may_collect() && ins.op() != IrOp::CALLG
    }
}

/// Emits a call of helper `id` with IR arguments `args` (every argument but the thread).
///
/// In C order: the instruction's snapshot first when the helper publishes, the `CARG` chain,
/// the `CALL*` its effects select and, for a raising helper, the `ERRCHK` right after it.
///
/// # Errors
/// The recording stops when the buffer is full or a fold proves a guard fails.
pub fn call(rec: &mut Recorder, id: CallId, args: &[IrRef]) -> RecResult<IrRef> {
    let info = info(id);
    debug_assert_eq!(args.len(), info.ir_args(), "{} argument count", info.name);
    // Unlike CALLG, a native helper publishes the pc/base but not the dirty slots.
    // A callback or a traceback could expose a frame whose cell still lives in SSA.
    let calls_python = info.effects.contains(Effects::PYTHON);
    if (calls_python || matches!(id, RAISE_CAUGHT | RAISE_THROUGH)) && rec.has_recorded_cell() {
        return Err(Abort("frame-exposing helper with an unpublished cell"));
    }
    // RAISE_THROUGH passes the unwound frames' locals in its tuple. Both native
    // raises only register a live view of the physical catching function frame;
    // they neither read its named slots nor run guest traceback hooks. A later
    // Python observer still needs materialization, as does handing off on return.
    if calls_python && rec.has_virtual_js_locals() {
        return Err(Abort("frame-exposing helper with virtual JS locals"));
    }
    if calls_python {
        // Python may reach and change any object, a virtual match array included.
        rec.virtual_matches.clear();
    }
    if info.effects.publishes() {
        rec.snap()?;
    }
    let mut chain = args.first().map_or(0, |first| first.0);
    for arg in args.iter().skip(1) {
        chain = rec.emit(IrOp::CARG, IrType::NIL, chain, arg.0)?.0;
    }
    let result = rec.emit(info.effects.call_op(), info.ret, chain, id.0)?;
    if info.effects.contains(Effects::RAISE) {
        rec.guard(IrOp::ERRCHK, result, IrRef(0))?;
    }
    Ok(result)
}

/// The running runtime of a helper's thread argument.
///
/// # Safety
/// `th` is the running thread, called from a trace that holds no other runtime borrow.
const unsafe fn runtime<'a>(th: *mut Thread) -> &'a mut Rt {
    // SAFETY: caller contract.
    unsafe { Rt::from_thread(th) }
}

/// [`BARRIER`].
///
/// # Safety
/// `th` is the running thread; `owner` is the start of a live heap object.
unsafe extern "C" fn barrier(th: *mut Thread, owner: *mut GcHeader) {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    // SAFETY: caller contract: a live object's start is not null.
    rt.barrier_object(unsafe { NonNull::new_unchecked(owner) });
}

/// # Safety
/// `th` is the running thread; the trace just stored into `index` of this exact list.
unsafe extern "C" fn list_barrier(th: *mut Thread, owner: Gc<List>, index: usize) {
    // SAFETY: caller contract.
    list::barrier_at(unsafe { runtime(th) }, owner, index);
}

/// # Safety
/// `th` is the running thread; the trace just overwrote this exact dict's `index`th entry.
unsafe extern "C" fn dict_barrier(th: *mut Thread, owner: Gc<Dict>, index: usize) {
    // SAFETY: caller contract.
    dict::barrier_at(unsafe { runtime(th) }, owner, index);
}

/// [`FLT_FLOORDIV`].
///
/// # Safety
/// `th` is the running thread; `b` is nonzero (the trace guards it), so nothing raises.
unsafe extern "C" fn flt_floordiv(th: *mut Thread, a: f64, b: f64) -> f64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    float::binary(rt, BinOp::FloorDiv, a, b).map_or(f64::NAN, Value::as_f64)
}

/// [`FLT_MOD`].
///
/// # Safety
/// As [`flt_floordiv`].
unsafe extern "C" fn flt_mod(th: *mut Thread, a: f64, b: f64) -> f64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    float::binary(rt, BinOp::Mod, a, b).map_or(f64::NAN, Value::as_f64)
}

/// [`FLT_POW`].
///
/// # Safety
/// `th` is the running thread with the trace's state published.
unsafe extern "C" fn flt_pow(th: *mut Thread, a: f64, b: f64) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    to_abi(float::binary(rt, BinOp::Pow, a, b))
}

/// [`DICT_GET`].
///
/// # Safety
/// `th` is the running thread; `dict` and `key` are live values.
unsafe extern "C" fn dict_get(th: *mut Thread, dict: Value, key: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    Gc::<Dict>::downcast(dict)
        .and_then(|dict| dict::lookup_fast(rt, dict, key).flatten())
        .unwrap_or(Value::MISSING)
        .to_bits()
}

/// [`DICT_LOOKUP`].
///
/// # Safety
/// `th` is the running thread; `dict` and `key` are live values.
unsafe extern "C" fn dict_lookup(th: *mut Thread, dict: Value, key: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    let Some(dict) = Gc::<Dict>::downcast(dict) else {
        cold_path();
        return Value::UNBOUND.to_bits();
    };
    match dict::lookup_fast(rt, dict, key) {
        Some(Some(value)) => value.to_bits(),
        Some(None) => Value::MISSING.to_bits(),
        None => Value::UNBOUND.to_bits(),
    }
}

/// [`FEED`].
///
/// # Safety
/// `th` is the running thread with the trace's state published; `g` is the generator whose
/// frame the trace runs as a fed loop frame, `item` a live value.
unsafe extern "C" fn feed(th: *mut Thread, g: Value, item: Value) -> u64 {
    // SAFETY: caller contract: the running thread of a live `VmThread`, borrowed only here.
    let vm = unsafe { VmThread::from_thread(th) };
    let taken = AnyGen::downcast(g).is_some_and(|object| generator::feed_traced(vm, object, item));
    Value::from_bool(taken).to_bits()
}

/// [`FEED_FLOAT_SUM`].
extern "C" fn feed_float_sum(g: Value) -> usize {
    AnyGen::downcast(g)
        .and_then(generator::feed_float_sum)
        .map_or(0, |sum| sum.as_ptr().addr())
}

/// [`FEED_INT_SUM`].
extern "C" fn feed_int_sum(g: Value) -> usize {
    AnyGen::downcast(g)
        .and_then(|g| generator::with_feed_int_sum(g, |s| core::ptr::from_mut(s).addr()))
        .unwrap_or(0)
}

/// [`GEN_NEW`].
///
/// # Safety
/// `th` is the running thread with the trace's state published; `func` is live.
unsafe extern "C" fn gen_new(th: *mut Thread, func: Value, nargs: i64) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    let Some(function) =
        Gc::<vm::function::Function>::exact(func).filter(|function| !function.entry().is_null())
    else {
        return Value::MISSING.to_bits();
    };
    let code = function.code();
    let Some(kind) = generator::GenKind::of(&code) else {
        return Value::MISSING.to_bits();
    };
    let made = generator::alloc(rt, kind, function).map(|object| {
        object.set_slot(rt, 0, object.value());
        // The trace stores every argument right after (no guard can exit in between that
        // keeps the object): writing the last parameter slot initialises the image up to it
        // (the slots below read as dead) with one barrier instead of one per parameter.
        if let Some(last) = usize::try_from(nargs)
            .ok()
            .filter(|&count| count != 0)
            .map(|count| code.param_base() + count - 1)
        {
            object.set_slot(rt, last, Value::NONE);
        }
        object.value()
    });
    allocated(rt, made)
}

/// [`GEN_PUSH`].
///
/// # Safety
/// `th` is the running thread; `caller` is the trace's loop frame, the innermost frame; `g` a
/// generator the trace suspended at a resume point, with no frame object; `ret` an instruction
/// word of the caller's execution copy.
unsafe extern "C" fn gen_push(
    th: *mut Thread,
    caller: *mut Value,
    g: Value,
    ret: *const abi::Ins,
    packed: i64,
) -> *mut Value {
    // SAFETY: caller contract: the running thread of a live `VmThread`, borrowed only here.
    let vm = unsafe { VmThread::from_thread(th) };
    let Some(object) = AnyGen::downcast(g) else {
        return core::ptr::null_mut();
    };
    let packed = packed.cast_unsigned();
    let ret_dst = u16::try_from(packed & 0xffff).unwrap_or(0);
    let flags = u16::try_from((packed >> 16) & 0xff).unwrap_or(0);
    let frames = u32::try_from((packed >> 24) & 0xff).unwrap_or(0);
    let room = usize::try_from(packed >> 32).unwrap_or(usize::MAX);
    // SAFETY: caller contract.
    unsafe { generator::push_traced(vm, object, caller, ret, ret_dst, flags, room, frames) }
}

/// [`GEN_RETIRE`].
///
/// # Safety
/// `th` is the running thread; `g` is the generator of the innermost `GEN` frame.
unsafe extern "C" fn gen_retire(th: *mut Thread, g: Value) {
    // SAFETY: caller contract: the running thread of a live `VmThread`, borrowed only here.
    let vm = unsafe { VmThread::from_thread(th) };
    if let Some(object) = AnyGen::downcast(g) {
        generator::finish_object(vm, object);
    }
}

/// The exact dict an exact `dict_values` view shows (`sum(d.values())` in [`seq_fold`]).
fn values_view_dict(view: Value) -> Option<Gc<Dict>> {
    let view = Gc::<instance::Instance>::downcast(view)?;
    if view.ty().builtin.get() != Some(BuiltinType::DictValues) {
        return None;
    }
    Gc::<Dict>::exact(view.fields().get(0))
}

/// [`SEQ_FOLD`].
extern "C" fn seq_fold(seq: Value, op: i64) -> u64 {
    if op == SEQ_SUM
        && let Some(dict) = values_view_dict(seq)
    {
        let missing = Value::MISSING.to_bits();
        let (mut sum, mut cursor) = (0_i64, 0);
        while let Some((_, item)) = dict::next_item(dict, &mut cursor) {
            if !item.is_int() {
                return missing;
            }
            let Some(next) = sum.checked_add(item.as_int()) else {
                cold_path();
                return missing;
            };
            sum = next;
        }
        return Value::int(sum).map_or(missing, Value::to_bits);
    }
    let (list, tuple);
    let items: &[Value] = if let Some(found) = Gc::<List>::exact(seq) {
        list = found;
        // SAFETY: nothing runs Python or touches the list during this pass.
        unsafe { list::items_slice(&list) }
    } else if let Some(found) = Gc::<Tuple>::exact(seq) {
        tuple = found;
        tuple::as_slice(&tuple)
    } else {
        return Value::MISSING.to_bits();
    };
    let missing = Value::MISSING.to_bits();
    if op == SEQ_SUM {
        let mut sum: i64 = 0;
        for item in items {
            if !item.is_int() {
                return missing;
            }
            let Some(next) = sum.checked_add(item.as_int()) else {
                cold_path();
                return missing;
            };
            sum = next;
        }
        return Value::int(sum).map_or(missing, Value::to_bits);
    }
    let Some((&first, rest)) = items.split_first() else {
        return missing;
    };
    let max = op == SEQ_MAX;
    if first.is_int() {
        let mut best = first;
        for &item in rest {
            if !item.is_int() {
                return missing;
            }
            let wins = if max {
                item.as_int() > best.as_int()
            } else {
                item.as_int() < best.as_int()
            };
            if wins {
                best = item;
            }
        }
        return best.to_bits();
    }
    if !first.is_kind(Kind::Float) {
        return missing;
    }
    let mut best = first;
    for &item in rest {
        if !item.is_kind(Kind::Float) {
            return missing;
        }
        let wins = if max {
            item.as_f64() > best.as_f64()
        } else {
            item.as_f64() < best.as_f64()
        };
        if wins {
            best = item;
        }
    }
    best.to_bits()
}

/// [`AWAIT_ITER`].
///
/// # Safety
/// `th` is the running thread with the trace's state published.
unsafe extern "C" fn await_iter(th: *mut Thread, value: Value) -> u64 {
    // SAFETY: caller contract: the running thread of a live `VmThread`, borrowed only here.
    let vm = unsafe { VmThread::from_thread(th) };
    to_abi(vm::coro::await_iterator(vm, value))
}

/// [`NATIVE_SEND_READY`].
///
/// # Safety
/// `th` is the running thread with the trace's state published.
unsafe extern "C" fn native_send_ready(th: *mut Thread, iterator: Value) -> u64 {
    // SAFETY: caller contract: the running thread of a live `VmThread`, borrowed only here.
    let vm = unsafe { VmThread::from_thread(th) };
    let Some(native) = vm::coro::native_send(vm, iterator) else {
        return Value::MISSING.to_bits();
    };
    if !(native.ready)(&vm.rt, iterator) {
        return Value::MISSING.to_bits();
    }
    match (native.send)(&mut vm.rt, iterator, Value::NONE) {
        Ok(generator::Sent::Returned(result)) => result.to_bits(),
        Ok(generator::Sent::Yielded(_)) => to_abi(Err(vm.rt.raise(
            objects::Exc::SystemError,
            "a ready native awaitable yielded",
        ))),
        Err(_) => Value::ERR.to_bits(),
    }
}

/// [`AWAIT_READY`].
///
/// # Safety
/// `th` is the running thread with the trace's state published.
unsafe extern "C" fn await_ready(th: *mut Thread, awaitable: Value) -> u64 {
    // SAFETY: caller contract: the running thread of a live `VmThread`, borrowed only here.
    let vm = unsafe { VmThread::from_thread(th) };
    vm::coro::native_awaitable(vm, awaitable)
        .and_then(|native| (native.awaited)(&mut vm.rt, awaitable))
        .unwrap_or(Value::MISSING)
        .to_bits()
}

/// [`AGEN_HOOKS`].
///
/// # Safety
/// `th` is the running thread with the trace's state published.
unsafe extern "C" fn agen_hooks(th: *mut Thread, g: Value) -> u64 {
    // SAFETY: caller contract: the running thread of a live `VmThread`, borrowed only here.
    let vm = unsafe { VmThread::from_thread(th) };
    let Some(object) = AnyGen::downcast(g) else {
        return Value::NONE.to_bits();
    };
    unit_to_abi(vm::coro::init_agen_hooks(vm, object))
}

/// [`AGEN_EXHAUSTED`].
///
/// # Safety
/// `th` is the running thread with the trace's state published.
unsafe extern "C" fn agen_exhausted(th: *mut Thread, g: Value) -> u64 {
    // SAFETY: caller contract: the running thread of a live `VmThread`, borrowed only here.
    let vm = unsafe { VmThread::from_thread(th) };
    let Some(object) = AnyGen::downcast(g) else {
        return to_abi(Err(vm.rt.raise(
            objects::Exc::SystemError,
            "agen_exhausted on a non-generator",
        )));
    };
    to_abi(vm::coro::agen_exhausted(vm, object))
}

/// [`GEN_REGISTER`].
///
/// # Safety
/// `th` is the running thread; `g` is a generator the trace suspends.
unsafe extern "C" fn gen_register(th: *mut Thread, g: Value) {
    // SAFETY: caller contract: the running thread of a live `VmThread`, borrowed only here.
    let vm = unsafe { VmThread::from_thread(th) };
    if let Some(object) = AnyGen::downcast(g) {
        generator::register_for_finalization(&mut vm.rt, object);
    }
}

/// [`GEN_WITHDRAW`].
///
/// # Safety
/// `th` is the running thread; `g` is a generator the trace just finished.
unsafe extern "C" fn gen_withdraw(th: *mut Thread, g: Value) {
    // SAFETY: caller contract: the running thread of a live `VmThread`, borrowed only here.
    let vm = unsafe { VmThread::from_thread(th) };
    if let Some(object) = AnyGen::downcast(g) {
        generator::withdraw_finalizer(&mut vm.rt, object);
    }
}

/// [`STR_EQ`].
extern "C" fn str_eq(a: Value, b: Value) -> u64 {
    // Most compared strs differ in length: decide those without the call.
    let equal = a == b
        || matches!((Gc::<Str>::exact(a), Gc::<Str>::exact(b)),
            (Some(a), Some(b)) if string::len(a) == string::len(b) && string::eq(a, b));
    Value::from_bool(equal).to_bits()
}

/// [`STR_NEXT`].
///
/// # Safety
/// `th` is the running thread; `iterator` is live.
unsafe extern "C" fn str_next(th: *mut Thread, iterator: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    let step = Gc::<objects::seqiter::SeqIter>::downcast(iterator)
        .and_then(|iterator| objects::seqiter::str_next(rt, iterator));
    match step {
        Some(Some(item)) => item.to_bits(),
        Some(None) => Value::MISSING.to_bits(),
        None => Value::UNBOUND.to_bits(),
    }
}

/// [`BYTES_EQ`]; `th` and both operands are live.
unsafe extern "C" fn bytes_eq(th: *mut Thread, a: Value, b: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    membership_bits(objects::bytes::compare_exact(rt, a, b, RichOp::Eq))
}

/// [`BYTES_ADD`]; `th` is published and both operands are live.
unsafe extern "C" fn bytes_add(th: *mut Thread, a: Value, b: Value, inplace: i64) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    let result = if inplace == 0 {
        objects::bytes::concat_exact(rt, a, b)
    } else {
        // SAFETY: no certificate is claimed: an exported bytearray is declined, so the trace
        // leaves to the interpreter's slow path, which collects obsolete views first
        // (ADR 0120).
        unsafe { objects::bytes::inplace_concat_exact(rt, a, b, false) }
    };
    result.map_or(Value::MISSING.to_bits(), to_abi)
}

/// [`TYPE_OF`]; `th` and the operand are live.
unsafe extern "C" fn type_of(th: *mut Thread, operand: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    rt.type_of(operand).value(rt).to_bits()
}

/// [`ATTR_LOOKUP`]; the recorder guards `obj`'s attribute plan. The inputs are live.
unsafe extern "C" fn attr_lookup(th: *mut Thread, obj: Value, name: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    let Some(namespace) = objects::attrs::existing_dict(rt, obj) else {
        return Value::MISSING.to_bits();
    };
    if dict::metadata(namespace).is_some() {
        return Value::UNBOUND.to_bits();
    }
    match dict::lookup_fast(rt, namespace, name) {
        Some(None) => Value::MISSING,
        Some(Some(value)) if !rt.is_lazy_import(value) => value,
        _ => Value::UNBOUND,
    }
    .to_bits()
}

/// [`ATTR_REPLACE`]; the recorder guards `obj`'s attribute plan. The inputs are live.
unsafe extern "C" fn attr_replace(th: *mut Thread, obj: Value, name: Value, value: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    let replaced = objects::attrs::existing_dict(rt, obj).is_some_and(|namespace| {
        dict::metadata(namespace).is_none() && dict::replace_fast(rt, namespace, name, value)
    });
    Value::from_bool(replaced).to_bits()
}

/// [`ATTR_FIELD`]; `field` belongs to the guarded object's layout.
unsafe extern "C" fn attr_field(th: *mut Thread, obj: Value, field: i64) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    objects::instance::field(rt, obj, field as u32).to_bits()
}

/// [`ATTR_FIELD_SET`]; `field` belongs to the guarded object's layout.
unsafe extern "C" fn attr_field_set(th: *mut Thread, obj: Value, field: i64, value: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    objects::instance::set_field(rt, obj, field as u32, value);
    Value::NONE.to_bits()
}

/// [`LOCK_ENTER`]; the thread's state is published; the manager is live.
unsafe extern "C" fn lock_enter(th: *mut Thread, manager: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    rt.type_of(manager)
        .lock_enter
        .get()
        .and_then(|enter| enter(rt, manager))
        .map_or(Value::MISSING.to_bits(), to_abi)
}

/// [`NEXT_FAST`]; `th` is published and the iterator is live.
unsafe extern "C" fn next_fast(th: *mut Thread, iterator: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    rt.type_of(iterator)
        .iternext_fast
        .get()
        .and_then(|step| step(rt, iterator))
        .map_or(Value::MISSING.to_bits(), to_abi)
}

/// [`NEW_ITER`].
///
/// # Safety
/// `th` is the running thread with the trace's state published; `object` is a live exact
/// list, tuple, str, dict, dict view or range, or the `range_iterator` type itself (an unsunk
/// `NEWITER` of kind 2: a fresh `range_iterator` of step 1 whose current value and remaining
/// count the trace stores next).
unsafe extern "C" fn new_iter(th: *mut Thread, object: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    if object == rt.ty(BuiltinType::RangeIterator).value(rt) {
        let result = range::exhausted_iter(rt);
        return allocated(rt, result);
    }
    // An exact range's iterator directly (its `__iter__`), without the method call.
    let exact_range = Some(object)
        .filter(|&object| rt.is_exact(object, BuiltinType::Range))
        .and_then(Gc::<range::Range>::downcast);
    let result = match exact_range {
        Some(range) => range::iter(rt, range),
        None => container::iter(rt, object),
    };
    allocated(rt, result)
}

/// [`CONTAINER_NEXT`].
///
/// # Safety
/// As [`new_iter`]; `iterator` is a live builtin dict or set iterator.
unsafe extern "C" fn container_next(th: *mut Thread, iterator: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    lookup_to_abi(container::next(rt, iterator))
}

/// [`NEW_DICT`].
///
/// # Safety
/// `th` is the running thread with the trace's state published.
unsafe extern "C" fn new_dict(th: *mut Thread) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    to_abi(dict::new(rt))
}

/// True for a slice part that converts without Python: an int or `None`.
const fn plain_part(part: Value) -> bool {
    part.is_int() || part.is_none()
}

/// True for a container whose slicing runs no Python on ordinary slice bounds.
fn sliceable(rt: &Rt, sequence: Value) -> bool {
    matches!(sequence.kind(), Kind::List | Kind::Tuple | Kind::Str)
        || objects::bytes::exact_type(rt, sequence).is_some()
}

/// [`SLICE_GET`].
///
/// # Safety
/// `th` is the running thread with the trace's state published; the values are live.
unsafe extern "C" fn slice_get(
    th: *mut Thread,
    sequence: Value,
    start: Value,
    stop: Value,
    step: Value,
) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    if ![start, stop, step].into_iter().all(plain_part) {
        return Value::UNBOUND.to_bits();
    }
    if let Some(items) = Gc::<List>::exact(sequence) {
        return to_abi(list::get_slice(rt, items, start, stop, step));
    }
    if objects::bytes::exact_type(rt, sequence).is_some() {
        return to_abi(objects::bytes::get_slice(rt, sequence, start, stop, step));
    }
    Value::UNBOUND.to_bits()
}

/// [`BYTES_SLICE_ADD`].
///
/// # Safety
/// As [`slice_get`].
unsafe extern "C" fn bytes_slice_add(
    th: *mut Thread,
    sequence: Value,
    start: Value,
    stop: Value,
    step: Value,
    suffix: Value,
) -> u64 {
    if ![start, stop, step].into_iter().all(plain_part) {
        return Value::MISSING.to_bits();
    }
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    objects::bytes::slice_add_exact(rt, sequence, start, stop, step, suffix)
        .map_or(Value::MISSING.to_bits(), to_abi)
}

/// [`LIST_SET_SLICE`].
///
/// # Safety
/// As [`slice_get`].
unsafe extern "C" fn list_set_slice(
    th: *mut Thread,
    target: Value,
    start: Value,
    stop: Value,
    step: Value,
    value: Value,
) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    let plain = [start, stop, step].into_iter().all(plain_part)
        && matches!(value.kind(), Kind::List | Kind::Tuple);
    let Some(items) = Gc::<List>::exact(target).filter(|_| plain) else {
        return Value::UNBOUND.to_bits();
    };
    unit_to_abi(list::set_slice(rt, items, start, stop, step, value))
}

extern "C" fn list_fill_slice(
    target: Value,
    start: Value,
    stop: Value,
    step: Value,
    value: Value,
    repeats: Value,
) -> u64 {
    if Gc::<List>::exact(target)
        .is_some_and(|target| list::fill_slice(target, [start, stop, step], value, repeats))
    {
        Value::NONE.to_bits()
    } else {
        Value::MISSING.to_bits()
    }
}

/// # Safety
/// `th` is the running thread and the allocating trace has published its roots.
unsafe extern "C" fn list_repeat(th: *mut Thread, source: Value, repeats: Value) -> u64 {
    let Some(source) = Gc::<List>::exact(source).filter(|_| repeats.is_int()) else {
        return Value::MISSING.to_bits();
    };
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    let result = list::repeat(rt, source, repeats.as_int() as isize);
    allocated(rt, result)
}

/// [`NEW_SLICE`].
///
/// # Safety
/// As [`slice_get`].
unsafe extern "C" fn new_slice(th: *mut Thread, start: Value, stop: Value, step: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    to_abi(objects::slice::new(rt, start, stop, step))
}

/// [`ITEM_SLICE`].
///
/// # Safety
/// As [`slice_get`].
unsafe extern "C" fn item_slice(th: *mut Thread, sequence: Value, key: Value) -> u64 {
    let Some(slice) = Gc::<objects::slice::Slice>::downcast(key) else {
        return Value::UNBOUND.to_bits();
    };
    let (start, stop, step) = objects::slice::parts(slice);
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    if ![start, stop, step].into_iter().all(plain_part) || !sliceable(rt, sequence) {
        return Value::UNBOUND.to_bits();
    }
    to_abi(container::getitem(rt, sequence, key))
}

/// [`NATIVE_METHOD`].
///
/// # Safety
/// `th` is the running thread with the trace's state published; the values are live (unused
/// arguments are any value).
unsafe extern "C" fn native_method(
    th: *mut Thread,
    callee: Value,
    receiver: Value,
    a0: Value,
    a1: Value,
    a2: Value,
) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    // A native-stack array: the conservative scan keeps the arguments alive.
    let args = [receiver, a0, a1, a2];
    let count = args[1..]
        .iter()
        .position(|arg| arg.is_missing())
        .unwrap_or(3);
    to_abi(objects::call::call(
        rt,
        callee,
        &args[..=count],
        Value::NONE,
    ))
}

/// [`TRACE_NATIVE`].
///
/// # Safety
/// `th` is the running thread with its trace state published; the values are live.
unsafe extern "C" fn trace_native(
    th: *mut Thread,
    callee: Value,
    names: Value,
    a0: Value,
    a1: Value,
    a2: Value,
) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    if tool_active(rt) {
        // As in `trace_foreign`: the call's events need the interpreter.
        return Value::MISSING.to_bits();
    }
    let args = [a0, a1, a2];
    let count = args
        .iter()
        .position(|arg| arg.is_missing())
        .unwrap_or(args.len());
    let args = &args[..count];
    let keywords = Gc::<Tuple>::exact(names).map_or(0, tuple::len);
    let result = match descr::native_entry(callee) {
        Some(NativeEntry::Bound { def, bound }) if count >= keywords => {
            def.trace.and_then(|call| call(rt, bound, args, names))
        }
        Some(NativeEntry::Unbound { def, owner }) if count > keywords => {
            def.trace.and_then(|call| {
                descr::receiver_fits(rt.type_of(args[0]), owner)
                    .then(|| call(rt, args[0], &args[1..], names))
                    .flatten()
            })
        }
        // A class-method descriptor called on a class of its owner, the class its receiver.
        None if count > keywords => descr::class_method_entry(callee).and_then(|(def, owner)| {
            let call = def.trace?;
            descr::class_fits(args[0], owner).then(|| call(rt, args[0], &args[1..], names)).flatten()
        }),
        _ => None,
    };
    result.map_or(Value::MISSING.to_bits(), to_abi)
}

/// The word-buffer provider of `object`'s class for [`BUFFER_AT`] and [`BUFFER_LEN`]: its
/// direct provider, or `Some(None)` for an exact memoryview; `None` for any other class.
pub(crate) fn buffer_provider(rt: &Rt, object: Value) -> Option<Option<CountedContiguousFn>> {
    if rt.is_exact(object, BuiltinType::MemoryView) {
        return Some(None);
    }
    // SAFETY: `buffer_span` is the only caller of the provider; see there.
    unsafe { objects::buffer::counted_contiguous_provider(&rt.type_of(object)) }.map(Some)
}

/// The live format, element shift, element count and address of element zero of a native
/// word buffer, described by its class's `provider` (the exact memoryview's view if `None`).
/// Neither the address nor the extent may be reused across an invalidating call.
#[inline]
fn buffer_span(
    rt: &Rt,
    object: Value,
    provider: Option<CountedContiguousFn>,
) -> Option<(u8, u32, usize, *mut u8)> {
    let (code, width, bytes, data) = match provider {
        Some(get) => {
            // The provider rejects other payloads and cannot run Python or collect. No
            // caller uses the pointer across an action that could invalidate the span.
            let parts = get(object, objects::buffer::BufferFlags::FORMAT)?;
            let &[code] = parts.format?.to_bytes() else { return None };
            (code, parts.itemsize, parts.len, parts.buf)
        }
        None => {
            let parts = objects::buffer::counted_view(rt, &object)?;
            let &[code @ (b'i' | b'q' | b'l')] = parts.format.as_bytes() else { return None };
            (code, parts.itemsize, parts.len, parts.buf)
        }
    };
    let shift = match (code, width) {
        (b'f' | b'i', 4) => 2,
        (b'q' | b'l', 8) => 3,
        _ => return None,
    };
    Some((code, shift, bytes >> shift, data))
}

/// The address of word `index` (negative from the end) of a span of `count` words.
#[inline]
fn span_word(shift: u32, count: usize, data: *mut u8, index: i64) -> Option<*mut u8> {
    let position = usize::try_from(if index < 0 { count as i64 + index } else { index }).ok()?;
    (position < count).then(|| data.wrapping_add(position << shift))
}

/// The live format, element count and transient address of one native word.
/// Neither the address nor the extent may be reused across an invalidating call.
pub(crate) fn buffer_word(rt: &Rt, object: Value, index: i64) -> Option<(u8, usize, *mut u8)> {
    let (code, shift, count, data) = buffer_span(rt, object, buffer_provider(rt, object)?)?;
    Some((code, count, span_word(shift, count, data, index)?))
}

/// A [`buffer_provider`] passed to a buffer helper as an address, null for `None`.
///
/// # Safety
/// `provider` is null or the address of a [`CountedContiguousFn`].
#[inline]
unsafe fn provider_arg(provider: *const ()) -> Option<CountedContiguousFn> {
    // SAFETY: caller contract.
    (!provider.is_null())
        .then(|| unsafe { core::mem::transmute::<*const (), CountedContiguousFn>(provider) })
}

/// # Safety
/// `th` is the executing trace's thread; the receiver is live and of a class whose
/// [`buffer_provider`] is at `provider`.
unsafe extern "C" fn buffer_at(
    th: *mut Thread,
    object: Value,
    index: i64,
    code: i64,
    provider: *const (),
) -> *mut u8 {
    // SAFETY: caller contract. No invalidating action can intervene before the pointer's use.
    let (rt, provider) = unsafe { (runtime(th), provider_arg(provider)) };
    buffer_span(rt, object, provider)
        .filter(|&(format, ..)| i64::from(format) == code)
        .and_then(|(_, shift, count, data)| span_word(shift, count, data, index))
        .unwrap_or(core::ptr::null_mut())
}

/// # Safety
/// As [`buffer_at`].
unsafe extern "C" fn buffer_len(
    th: *mut Thread,
    object: Value,
    code: i64,
    provider: *const (),
) -> i64 {
    // SAFETY: caller contract. An empty or mismatched buffer admits no index.
    let (rt, provider) = unsafe { (runtime(th), provider_arg(provider)) };
    buffer_span(rt, object, provider)
        .filter(|&(format, ..)| i64::from(format) == code)
        .map_or(0, |(_, _, count, _)| count as i64)
}

/// What a direct call of a native's trace body passes as its receiver ([`direct_body`]).
#[derive(Clone, Copy)]
pub enum DirectReceiver {
    /// The callee's own receiver, which its identity fixes.
    Bound(Value),
    /// The call's first value, an object of an exact type the trace guards (a method
    /// descriptor's instance).
    Instance,
    /// The call's first value, a class the trace guards by identity (a class-method
    /// descriptor's class).
    Class,
}

/// The definition and trace body of the native `callee` and the receiver a call whose first
/// value is `first` gives the body, when compiled code may call the body directly under the
/// callee's identity and definition guards ([`TRACE_NATIVE_DIRECT`],
/// [`natives::JS_NATIVE_THREE`]) instead of through [`TRACE_NATIVE`]'s window. `None` for a
/// callee without a trace body, one made per use, or a first value its descriptor would
/// refuse. Pure.
pub fn direct_body(
    rt: &Rt,
    callee: Value,
    first: Option<Value>,
) -> Option<(&'static MethodDef, &'static objects::typeobj::TraceFn, DirectReceiver)> {
    let (def, receiver) = match descr::native_entry(callee) {
        // A function bound to `None`, a module or a class is one object for the program's
        // life; one bound to anything else (a promise's resolving function) is made per
        // use, and an identity guard on it would fail at every execution.
        Some(NativeEntry::Bound { def, bound })
            if bound.is_none()
                || Gc::<Type>::downcast(bound).is_some()
                || Gc::<vm::module::Module>::downcast(bound).is_some() =>
        {
            (def, DirectReceiver::Bound(bound))
        }
        Some(NativeEntry::Bound { .. }) => return None,
        Some(NativeEntry::Unbound { def, owner }) => {
            let first = first.filter(|first| first.kind() == Kind::Obj)?;
            (def, descr::receiver_fits(rt.type_of(first), owner).then_some(DirectReceiver::Instance)?)
        }
        None => {
            let (def, owner) = descr::class_method_entry(callee)?;
            (def, descr::class_fits(first?, owner).then_some(DirectReceiver::Class)?)
        }
    };
    Some((def, def.trace.as_ref()?, receiver))
}

/// [`TRACE_NATIVE_DIRECT`].
///
/// # Safety
/// As [`trace_native`]. `body` points into a static definition pinned by a callee/slot and
/// definition guard; `receiver` fits it and `count` is the actual argument count (0..=2).
unsafe extern "C" fn trace_native_direct(
    th: *mut Thread,
    body: *const objects::typeobj::TraceFn,
    receiver: Value,
    count: usize,
    a0: Value,
    a1: Value,
) -> u64 {
    // SAFETY: the running thread and the static definition are guaranteed by the call site.
    let (rt, body) = unsafe { (runtime(th), *body) };
    if tool_active(rt) {
        cold_path();
        return Value::MISSING.to_bits();
    }
    let args = [a0, a1];
    body(rt, receiver, &args[..count], Value::NONE).map_or(Value::MISSING.to_bits(), to_abi)
}

/// The entry of a leaf definition's call-table row ([`typed::leaf`]): `def`'s boxed body
/// with `receiver` and the first `count` of `a0`, `a1` (`MethodDef::as_leaf`). The recorder
/// fixed an arity the body takes (`descr::def_takes`) and the receiver check, so the body
/// always runs; its result or `Value::ERR` with the exception pending.
///
/// # Safety
/// `th` is the executing trace's thread; `def` is a static definition pinned by a callee or
/// slot guard and a definition guard; `count` is at most 2.
pub(crate) unsafe extern "C" fn trace_leaf(
    th: *mut Thread,
    def: *const MethodDef,
    receiver: Value,
    count: usize,
    a0: Value,
    a1: Value,
) -> u64 {
    // SAFETY: the running thread and the static definition are guaranteed by the call site.
    let (rt, def) = unsafe { (runtime(th), &*def) };
    // A native-stack array: the conservative scan keeps the arguments alive.
    let args = [a0, a1];
    match descr::call_def(rt, def, receiver, &args[..count]) {
        Some(result) => to_abi(result),
        None => {
            cold_path();
            to_abi(Err(rt.raise(objects::Exc::SystemError, "a leaf call with an arity its body refuses")))
        }
    }
}

/// [`TRACE_FOREIGN`].
///
/// # Safety
/// As [`trace_native`].
unsafe extern "C" fn trace_foreign(
    th: *mut Thread,
    callee: Value,
    names: Value,
    a0: Value,
    a1: Value,
    a2: Value,
) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    if tool_active(rt) {
        // A profile or trace function or a monitoring tool turned on while the trace ran (a
        // Python callback inside an earlier call): the interpreter runs this call, with its
        // events, and what follows.
        return Value::MISSING.to_bits();
    }
    // A native-stack array: the conservative scan keeps the arguments alive.
    let args = [a0, a1, a2];
    let count = args
        .iter()
        .position(|arg| arg.is_missing())
        .unwrap_or(args.len());
    let args = &args[..count];
    let keywords = Gc::<Tuple>::exact(names).map_or(0, tuple::len);
    let (def, self_, args) = match descr::native_entry(callee) {
        Some(NativeEntry::Bound { def, bound }) if count >= keywords => (def, bound, args),
        Some(NativeEntry::Unbound { def, owner })
            if count > keywords && descr::receiver_fits(rt.type_of(args[0]), owner) =>
        {
            (def, args[0], &args[1..])
        }
        _ => return Value::MISSING.to_bits(),
    };
    match foreign_body(def) {
        Some(f) if def.trace.is_none() => to_abi(f(rt, def, self_, args, names)),
        _ => Value::MISSING.to_bits(),
    }
}

/// [`TRACE_CDIRECT`].
///
/// # Safety
/// As [`trace_native`]; `site` came from the registered `ForeignDirect::site` for `callee`
/// and the number of arguments passed, and a method descriptor's receiver fits its owner
/// (the trace guards its type version).
unsafe extern "C" fn trace_cdirect(
    th: *mut Thread,
    site: usize,
    callee: Value,
    a0: Value,
    a1: Value,
    a2: Value,
) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    let Some(direct) = descr::foreign_direct().filter(|_| !tool_active(rt)) else {
        // As in `trace_foreign`: the call's events need the interpreter.
        return Value::MISSING.to_bits();
    };
    // A native-stack array: the conservative scan keeps the arguments alive.
    let args = [a0, a1, a2];
    let count = args
        .iter()
        .position(|arg| arg.is_missing())
        .unwrap_or(args.len());
    // SAFETY: caller contract.
    to_abi(unsafe { (direct.call)(rt, site, callee, &args[..count]) })
}

/// [`TRACING_OFF`].
///
/// # Safety
/// `th` is the running thread.
unsafe extern "C" fn tracing_off(th: *mut Thread) -> i64 {
    // SAFETY: caller contract.
    i64::from(!tool_active(unsafe { runtime(th) }))
}

/// True while `sys.settrace`, `sys.setprofile` or a `sys.monitoring` tool is active on the
/// running thread: a traced call of a native definition then declines (before any effect),
/// so the interpreter runs it with its `c_call`/`c_return` events.
const fn tool_active(rt: &mut Rt) -> bool {
    // SAFETY: every helper's runtime is the `rt` field of the running `VmThread`; only the
    // returned reference is used here.
    unsafe { VmThread::from_rt(rt) }.tracing_active()
}

/// The shared body of a C API method definition (`NativeFn::Foreign`).
///
/// That is a C function of any calling convention, or a C slot's wrapper, which
/// [`TRACE_NATIVE`] calls for a definition
/// without a trace body (the direct C calls of `docs/design/jit-c-calls.md`).
pub fn foreign_body(def: &MethodDef) -> Option<ForeignFn> {
    match def.kind {
        MethodKind::Method(NativeFn::Foreign(f))
        | MethodKind::ClassMethod(NativeFn::Foreign(f))
        | MethodKind::StaticMethod(NativeFn::Foreign(f)) => Some(f),
        _ => None,
    }
}

/// The normalised `[lo, lo + count)` range `seq[start:stop]` selects (step 1) of a
/// sequence of length `len`, for int or `None` parts (checked by the caller).
fn plain_range(rt: &mut Rt, start: Value, stop: Value, len: usize) -> Option<(usize, usize)> {
    let (start, stop, step) = objects::slice::unpack_parts(rt, start, stop, Value::NONE).ok()?;
    let (lo, _, _, count) = objects::slice::normalize(start, stop, step, len);
    Some((usize::try_from(lo).ok()?, count))
}

/// [`SLICE_REV`].
///
/// # Safety
/// `th` is the running thread with the trace's state published; the values are live.
unsafe extern "C" fn slice_rev(th: *mut Thread, sequence: Value, start: Value, stop: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    if ![start, stop].into_iter().all(plain_part) || !sliceable(rt, sequence) {
        return Value::UNBOUND.to_bits();
    }
    let Ok(len) = container::len(rt, sequence) else {
        return Value::ERR.to_bits();
    };
    let Some((lo, count)) = plain_range(rt, start, stop, len) else {
        return Value::UNBOUND.to_bits();
    };
    // The same items backwards: from the last selected index down to `lo` (a `None` stop
    // when `lo` is 0, since -1 would count from the end).
    let index = |at: usize| i64::try_from(at).ok().and_then(Value::int);
    let parts = if count == 0 {
        index(0).map(|zero| (zero, zero))
    } else if lo == 0 {
        index(count - 1).map(|first| (first, Value::NONE))
    } else {
        index(lo + count - 1).zip(index(lo - 1))
    };
    let (Some((first, last)), Some(back)) = (parts, Value::int(-1)) else {
        return Value::UNBOUND.to_bits();
    };
    if matches!(sequence.kind(), Kind::Tuple | Kind::Str) {
        let Ok(key) = objects::slice::new(rt, first, last, back) else {
            return Value::ERR.to_bits();
        };
        return to_abi(container::getitem(rt, sequence, key));
    }
    // SAFETY: caller contract.
    unsafe { slice_get(th, sequence, first, last, back) }
}

/// [`NUM_ARITH`].
///
/// # Safety
/// `th` is the running thread with the trace's state published; the values are live.
unsafe extern "C" fn num_arith(th: *mut Thread, a: Value, b: Value, op: u32) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    let exact = number::is_exact_number(a) && number::is_exact_number(b);
    let Some(&op) = BinOp::ALL.get(op as usize).filter(|_| exact) else {
        return Value::UNBOUND.to_bits();
    };
    if (a.is_bigint() || b.is_bigint())
        && let (Some(x), Some(y)) = (objects::int::small(a), objects::int::small(b))
        && let Some(result) = objects::numeric::small_binary(rt, op, x, y)
    {
        return to_abi(result);
    }
    to_abi(objects::numeric::binary(rt, op, a, b))
}

/// [`STR_BUILD`].
///
/// # Safety
/// `th` is the running thread with the trace's state published; the values are live (unused
/// parts are any value).
unsafe extern "C" fn str_build(
    th: *mut Thread,
    n: i64,
    p0: Value,
    p1: Value,
    p2: Value,
    p3: Value,
) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    // A native-stack array: the conservative scan keeps the parts alive.
    let parts = [p0, p1, p2, p3];
    let count = usize::try_from(n & 0xff).map_or(0, |n| n.min(parts.len()));
    let parts = &parts[..count];
    if count < 2 || !parts.iter().all(|&part| Gc::<Str>::exact(part).is_some()) {
        return Value::UNBOUND.to_bits();
    }
    to_abi(if n & STR_BUILD_JS != 0 { format::build_js_str(rt, parts) } else { format::build_str(rt, parts) })
}

/// [`STR_PLAN`].
///
/// # Safety
/// `th` is the running thread with the trace's state published; the values are live (unused
/// parts are any value).
unsafe extern "C" fn str_plan(
    th: *mut Thread,
    plan: Value,
    p0: Value,
    p1: Value,
    p2: Value,
    p3: Value,
) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    let unbound = Value::UNBOUND.to_bits();
    let Some(plan) = Gc::<Tuple>::exact(plan) else {
        cold_path();
        return unbound;
    };
    let items = tuple::as_slice(&plan);
    if items.len() > STR_PLAN_ITEMS || vm::tracemalloc::is_tracing() {
        cold_path();
        return unbound;
    }
    // A native-stack array: the conservative scan keeps the values alive.
    let values = [p0, p1, p2, p3];
    format::build_plan(rt, items, &values).map_or(unbound, to_abi)
}

/// The compact plan sink for a builtin called with one particular keyword.
pub(super) fn plan_sink(callee: Value, names: Value) -> Option<objects::typeobj::TracePlan> {
    let NativeEntry::Bound { def, .. } = descr::native_entry(callee)? else {
        return None;
    };
    let sink = def.trace_plan?;
    let names = Gc::<Tuple>::exact(names)?;
    let &[key] = tuple::as_slice(&names) else {
        return None;
    };
    let key = Gc::<Str>::exact(key)?;
    (string::narrow_units(&key)? == sink.keyword.as_bytes()).then_some(sink)
}

/// [`STR_PLAN_WRITE`]. On refusal, the side exit materializes the exact text
/// from its `VSTR` snapshot and executes the original call.
///
/// # Safety
/// `th` is the running thread with the trace's state published; the values are live.
unsafe extern "C" fn str_plan_write(
    th: *mut Thread,
    plan: Value,
    p0: Value,
    p1: Value,
    callee: Value,
    file: Value,
) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    let missing = Value::MISSING.to_bits();
    if tool_active(rt) || vm::tracemalloc::is_tracing() {
        return missing;
    }
    let Some(sink) = descr::native_def(callee).and_then(|def| def.trace_plan) else {
        return missing;
    };
    let Some(plan) = Gc::<Tuple>::exact(plan) else {
        return missing;
    };
    let items = tuple::as_slice(&plan);
    if items.len() > STR_PLAN_ITEMS {
        return missing;
    }
    (sink.write)(rt, file, items, &[p0, p1]).map_or(missing, to_abi)
}

/// [`STR_PLAN_LEN`].
///
/// # Safety
/// `th` is the running thread; the plan and arguments are live.
unsafe extern "C" fn str_plan_len(
    th: *mut Thread,
    plan: Value,
    p0: Value,
    p1: Value,
    p2: Value,
    p3: Value,
) -> i64 {
    let Some(plan) = Gc::<Tuple>::exact(plan) else {
        return -1;
    };
    let items = tuple::as_slice(&plan);
    if items.len() > STR_PLAN_ITEMS || vm::tracemalloc::is_tracing() {
        return -1;
    }
    // SAFETY: caller contract; this helper only reads runtime state and immutable inputs.
    let rt = unsafe { runtime(th) };
    format::plan_length(rt, items, &[p0, p1, p2, p3])
        .and_then(|n| i64::try_from(n).ok())
        .unwrap_or(-1)
}

/// [`FORMAT_SPEC`].
///
/// # Safety
/// `th` is the running thread with the trace's state published; `value` is live.
unsafe extern "C" fn format_spec(th: *mut Thread, value: Value, word: i64) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    to_abi(format::format_compact(rt, value, word as u64))
}

/// The most inlined frames [`RAISE_THROUGH`] takes (its frame list is gathered on the
/// native stack).
const RAISE_THROUGH_FRAMES: usize = 16;

/// [`RAISE_THROUGH`].
///
/// # Safety
/// `th` is the running thread of a live `VmThread` with the trace's state published (its
/// base is the loop frame); the values are live.
unsafe extern "C" fn raise_through(
    th: *mut Thread,
    exception: Value,
    shape: Value,
    locals: Value,
) -> u64 {
    // SAFETY: caller contract: the running thread of a live `VmThread`, borrowed only here.
    let vm = unsafe { VmThread::from_thread(th) };
    let unbound = Value::UNBOUND.to_bits();
    let (Some(shape), Some(values)) = (Gc::<Tuple>::exact(shape), Gc::<Tuple>::exact(locals))
    else {
        return unbound;
    };
    let Some((&loop_pc, shape)) = tuple::as_slice(&shape).split_last() else {
        return unbound;
    };
    let pc_of = |pc: Value| {
        pc.is_int()
            .then(|| u32::try_from(pc.as_int()).ok())
            .flatten()
    };
    let Some(loop_pc) = pc_of(loop_pc) else {
        return unbound;
    };
    let (inlined, rest) = shape.as_chunks::<2>();
    if !rest.is_empty() || inlined.len() > RAISE_THROUGH_FRAMES {
        return unbound;
    }
    // The frame list lives on the native stack (conservatively scanned, as are `exception`,
    // `shape` and `locals`, the immutable tuple the entries share) across the allocations.
    let mut frames = [(Value::NONE, 0_u32, Value::NONE, 0_usize); RAISE_THROUGH_FRAMES];
    let mut offset = 0;
    for (frame, &[function, pc]) in frames.iter_mut().zip(inlined) {
        let function = if function.is_none() {
            let Some(function) = tuple::item_at(values, offset) else { return unbound };
            offset += 1;
            function
        } else {
            function
        };
        let (Some(callee), Some(pc)) = (Gc::<vm::function::Function>::exact(function), pc_of(pc))
        else {
            return unbound;
        };
        let count = callee.code().nlocals();
        let shared = if count == 0 { Value::NONE } else { locals };
        *frame = (function, pc, shared, offset);
        offset += count;
    }
    if offset != tuple::len(values) {
        return unbound;
    }
    let frames = &frames[..inlined.len()];
    // SAFETY: the trace has published its live physical loop frame.
    let loop_function = unsafe { vm::frame::header(vm.rt.th.base, abi::FUNC_SLOT) };
    vm::unwind::raise_through_shared(vm, exception, frames, loop_function, loop_pc)
        .unwrap_or(Value::UNBOUND)
        .to_bits()
}

/// [`DICT_MERGE_STR`].
///
/// # Safety
/// `th` is the running thread with the trace's state published; the values are live.
unsafe extern "C" fn dict_merge_str(th: *mut Thread, target: Value, source: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    let (Some(target), Some(source)) = (Gc::<Dict>::exact(target), Gc::<Dict>::exact(source))
    else {
        return Value::MISSING.to_bits();
    };
    let mut cursor = 0;
    while let Some((key, _)) = dict::next_item(source, &mut cursor) {
        let fresh = Gc::<Str>::exact(key).is_some_and(|key| dict::get_str(target, key).is_none());
        if !fresh {
            return Value::MISSING.to_bits();
        }
    }
    let mut cursor = 0;
    while let Some((key, value)) = dict::next_item(source, &mut cursor) {
        if let Err(raised) = dict::setitem(rt, target, key, value) {
            return unit_to_abi(Err(raised));
        }
    }
    Value::NONE.to_bits()
}

/// [`LIST_EXTEND`].
///
/// # Safety
/// `th` is the running thread with the trace's state published; the values are live.
unsafe extern "C" fn list_extend(th: *mut Thread, target: Value, source: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    let Some(target) = Gc::<List>::exact(target) else {
        return Value::MISSING.to_bits();
    };
    if Gc::<List>::exact(source).is_none() && Gc::<Tuple>::exact(source).is_none() {
        return Value::MISSING.to_bits();
    }
    unit_to_abi(list::extend(rt, target, source))
}

/// [`GETSET_GET`].
///
/// # Safety
/// `th` is the running thread with the trace's state published; the values are live.
unsafe extern "C" fn getset_get(th: *mut Thread, descriptor: Value, object: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    to_abi(objects::descr::getset_get(rt, descriptor, object))
}

/// [`NEW_DIRECT`].
///
/// # Safety
/// `th` is the running thread with the trace's state published; the values are live.
unsafe extern "C" fn new_direct(
    th: *mut Thread,
    class: Value,
    nargs: i64,
    a0: Value,
    a1: Value,
) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    let Some(ty) = Gc::<Type>::downcast(class) else {
        return Value::UNBOUND.to_bits();
    };
    // A native-stack array: the conservative scan keeps the arguments alive.
    let args = [a0, a1];
    let count = usize::try_from(nargs & 0xff).map_or(0, |n| n.min(args.len()));
    if nargs & NEW_DIRECT_ALLOCATES != 0 {
        return to_abi(objects::exceptions::construct_allocating(
            rt,
            ty,
            &args[..count],
        ));
    }
    let Some(construct) = objects::typeops::direct_construct(rt, ty) else {
        return Value::UNBOUND.to_bits();
    };
    to_abi(construct(rt, ty, &args[..count]))
}

/// [`STR_JOIN_ITEMS`].
///
/// # Safety
/// As [`str_build`].
unsafe extern "C" fn str_join_items(
    th: *mut Thread,
    separator: Value,
    n: i64,
    i0: Value,
    i1: Value,
    i2: Value,
) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    let items = [i0, i1, i2];
    let count = usize::try_from(n).map_or(0, |n| n.min(items.len()));
    let exact = |value: &Value| Gc::<Str>::exact(*value).is_some();
    if count == 0 || !exact(&separator) || !items[..count].iter().all(exact) {
        cold_path();
        return Value::UNBOUND.to_bits();
    }
    // A native-stack array: the conservative scan keeps the parts alive.
    let mut parts = [Value::NONE; 5];
    let mut used = 0;
    for (index, &item) in items[..count].iter().enumerate() {
        if index != 0 {
            parts[used] = separator;
            used += 1;
        }
        parts[used] = item;
        used += 1;
    }
    to_abi(format::build_str(rt, &parts[..used]))
}

/// [`RAISED_BY`].
///
/// # Safety
/// `th` is the running thread with the trace's state published; the values are live.
unsafe extern "C" fn raised_by(th: *mut Thread, kind: i64, a: Value, b: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    let result = match kind {
        0 => container::getitem(rt, a, b),
        1 => objects::call::call(rt, a, &[b], Value::NONE),
        _ => return Value::UNBOUND.to_bits(),
    };
    if result.is_ok() {
        return Value::UNBOUND.to_bits();
    }
    rt.take_exception().to_bits()
}

/// [`RAISE_CAUGHT`].
///
/// # Safety
/// `th` is the running thread of a live `VmThread` with the trace's state published (its
/// base is the loop frame, which runs `function`); the values are live.
unsafe extern "C" fn raise_caught(
    th: *mut Thread,
    exception: Value,
    function: Value,
    pc: Value,
) -> u64 {
    // SAFETY: caller contract: the running thread of a live `VmThread`, borrowed only here.
    let vm = unsafe { VmThread::from_thread(th) };
    let Some(pc) = pc
        .is_int()
        .then(|| u32::try_from(pc.as_int()).ok())
        .flatten()
    else {
        return Value::UNBOUND.to_bits();
    };
    vm::unwind::raise_caught(vm, exception, function, pc)
        .unwrap_or(Value::UNBOUND)
        .to_bits()
}

/// [`EXC_SWAP`].
///
/// # Safety
/// `th` is the running thread of a live `VmThread`; `value` is live.
unsafe extern "C" fn exc_swap(th: *mut Thread, value: Value) -> u64 {
    // SAFETY: caller contract: the running thread of a live `VmThread`, borrowed only here.
    let vm = unsafe { VmThread::from_thread(th) };
    let previous = vm.top_handled();
    vm.set_top_handled(value);
    previous.to_bits()
}

/// [`EXC_SET`].
///
/// # Safety
/// As [`exc_swap`].
unsafe extern "C" fn exc_set(th: *mut Thread, value: Value) -> u64 {
    // SAFETY: caller contract: the running thread of a live `VmThread`, borrowed only here.
    let vm = unsafe { VmThread::from_thread(th) };
    vm.set_top_handled(value);
    Value::NONE.to_bits()
}

/// [`LIST_CONCAT`].
///
/// # Safety
/// `th` is the running thread with the trace's state published; the values are live.
unsafe extern "C" fn list_concat(th: *mut Thread, a: Value, b: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    match (Gc::<List>::exact(a), Gc::<List>::exact(b)) {
        (Some(a), Some(b)) => to_abi(list::concat(rt, a, b)),
        _ => Value::ERR.to_bits(),
    }
}

/// [`UNBOX_WIDE`].
extern "C" fn unbox_wide(value: Value) -> i64 {
    if !(value.is_int() || value.is_bigint()) {
        return i64::MIN;
    }
    objects::int::to_i64(value).unwrap_or(i64::MIN)
}

/// [`BOX_WIDE`].
///
/// # Safety
/// `th` is the running thread with the trace's state published.
unsafe extern "C" fn box_wide(th: *mut Thread, value: i64) -> u64 {
    if let Some(immediate) = Value::int(value) {
        return immediate.to_bits();
    }
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    let boxed = objects::int::from_i64(rt, value);
    allocated(rt, boxed)
}

/// [`NUM_COMPARE`].
extern "C" fn num_compare(a: Value, b: Value, op: u32) -> u64 {
    let exact = number::is_exact_number(a) && number::is_exact_number(b);
    let Some(&op) = RICH_OPS.get(op as usize).filter(|_| exact) else {
        return Value::UNBOUND.to_bits();
    };
    let holds = if let Some(order) = objects::int::exact_order(a, b) {
        op.holds(order)
    } else {
        objects::numeric::compare(a, b, op)
    };
    Value::from_bool(holds).to_bits()
}

/// [`SLICE_REV_BY`].
///
/// # Safety
/// As [`slice_rev`].
unsafe extern "C" fn slice_rev_by(th: *mut Thread, sequence: Value, slice: Value) -> u64 {
    let Some(slice) = Gc::<objects::slice::Slice>::downcast(slice) else {
        return Value::UNBOUND.to_bits();
    };
    let (start, stop, step) = objects::slice::parts(slice);
    if !step.is_none() {
        return Value::UNBOUND.to_bits();
    }
    // SAFETY: caller contract.
    unsafe { slice_rev(th, sequence, start, stop) }
}

/// [`LIST_REVERSE_RANGE`].
///
/// # Safety
/// As [`slice_rev`].
unsafe extern "C" fn list_reverse_range(
    th: *mut Thread,
    target: Value,
    start: Value,
    stop: Value,
) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    let Some(items) = Gc::<List>::exact(target).filter(|_| plain_part(start) && plain_part(stop))
    else {
        return Value::UNBOUND.to_bits();
    };
    list::reverse_unit_slice(rt, items, start, stop);
    Value::NONE.to_bits()
}

/// [`SET_REMOVE`].
///
/// # Safety
/// `th` is the running thread; the values are live.
unsafe extern "C" fn set_remove(
    th: *mut Thread,
    target: Value,
    key: Value,
    missing_ok: i64,
) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    let items = Gc::<set::Set>::downcast(target).filter(|_| rt.is_exact(target, BuiltinType::Set));
    let Some(items) = items else {
        return Value::UNBOUND.to_bits();
    };
    // One probe locates and removes; an absent key for `remove` changes nothing either.
    match set::remove_fast(rt, items, key) {
        Some(true) => Value::NONE.to_bits(),
        Some(false) if missing_ok != 0 => Value::NONE.to_bits(),
        _ => Value::UNBOUND.to_bits(),
    }
}

/// [`DICT_ITER_NEXT`].
extern "C" fn dict_iter_next(iterator: Value, mode: i64) -> usize {
    let Some(it) = Gc::<dict::DictIter>::downcast(iterator) else {
        cold_path();
        return DICT_ITER_RAISES;
    };
    match mode {
        DICT_ITER_END_ONLY if dict::entry_ahead(it) != Some(true) => return DICT_ITER_RAISES,
        DICT_ITER_EXACT_SOURCE if !it.has_exact_source() => {
            cold_path();
            return DICT_ITER_RAISES;
        }
        _ => {}
    }
    dict::next_entry_slot(it).map_or(DICT_ITER_RAISES, <*const Value>::addr)
}

/// [`SET_CONTAINS`].
///
/// # Safety
/// `th` is the running thread; `container` is a live exact set or frozenset.
unsafe extern "C" fn set_contains(th: *mut Thread, container: Value, key: Value) -> u64 {
    if key.is_int_or_bool() {
        // The common int probe needs no runtime and no stack frame: the first slot decides
        // most tests, the rest of the probe sequence is a tail call.
        return match set::contains_int_first(container, key) {
            Some(found) => membership_bits(Some(found)),
            None => set_contains_int(container, key),
        };
    }
    // SAFETY: caller contract.
    unsafe { set_contains_other(th, container, key) }
}

/// [`set_contains`] for an immediate int key whose first probe slot did not decide it.
#[inline(never)]
fn set_contains_int(container: Value, key: Value) -> u64 {
    membership_bits(set::contains_known_int(container, key))
}

/// [`set_contains`] for a key that is not an immediate int (a float or exact str hashes
/// through the runtime), kept out of line.
///
/// # Safety
/// As [`set_contains`].
#[inline(never)]
unsafe fn set_contains_other(th: *mut Thread, container: Value, key: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    membership_bits(set::contains_known(rt, container, key))
}

/// A membership outcome as `True`, `False` or `MISSING` (Python must decide).
const fn membership_bits(found: Option<bool>) -> u64 {
    match found {
        Some(true) => Value::TRUE.to_bits(),
        Some(false) => Value::FALSE.to_bits(),
        None => Value::MISSING.to_bits(),
    }
}

/// [`GLOBAL_LOOKUP`].
extern "C" fn global_lookup(globals: Value, builtins: Value, name: Value) -> u64 {
    global_lookup_now(globals, builtins, name).to_bits()
}

/// What [`GLOBAL_LOOKUP`] returns for these arguments now (the recorder's outcome).
pub fn global_lookup_now(globals: Value, builtins: Value, name: Value) -> Value {
    let lookup = || {
        let text = Gc::<Str>::exact(name)?;
        let globals = Gc::<Dict>::exact(globals)?;
        if dict::has_accessors(globals) {
            return None;
        }
        dict::get_str(globals, text).or_else(|| {
            let builtins = Gc::<Dict>::exact(builtins)?;
            if dict::has_accessors(builtins) {
                return None;
            }
            dict::get_str(builtins, text)
        })
    };
    lookup()
        .filter(|&value| !vm::import::is_lazy(value))
        .unwrap_or(Value::UNBOUND)
}

/// [`MAKE_FUNCTION`].
///
/// # Safety
/// As [`native_method`]; `code` is an exact code object and `parent` an exact function.
unsafe extern "C" fn make_function(
    th: *mut Thread,
    code: Value,
    spec: i64,
    parent: Value,
    w0: Value,
    w1: Value,
) -> u64 {
    // SAFETY: caller contract.
    let vm = unsafe { VmThread::from_thread(th) };
    let code = Gc::<vm::code::Code>::downcast(code).expect("MAKE_FUNCTION code constant");
    let parent = Gc::<vm::function::Function>::exact(parent).expect("frame function");
    if spec == vm::code::CLOSURE_SPEC {
        return make_shared_function(vm, code, parent, w0);
    }
    let spec = vm::code::window_spec(Value::int(spec).expect("MAKE_FUNCTION spec constant"));
    // A native-stack array: the conservative scan keeps the window alive.
    let window = [w0, w1];
    // A closure without optional inputs, when the heap grants both objects at once.
    if spec.inputs.is_empty()
        && let Some(function) = vm::function::try_new(vm, code, parent.globals(), parent.builtins())
    {
        let cells = spec.cells as usize;
        if cells == 0 {
            return function.value(&vm.rt).to_bits();
        }
        if let Some(closure) = tuple::try_from_slice(&mut vm.rt, &window[..cells]) {
            vm::function::init_field(&vm.rt, function, vm::function::FunctionField::Closure, closure);
            return function.value(&vm.rt).to_bits();
        }
    }
    let Ok(function) = vm::function::new(vm, code, parent.globals(), parent.builtins()) else {
        return Value::ERR.to_bits();
    };
    let mut offset = 0;
    for (flag, field) in [
        (
            compiler::FunctionInputs::DEFAULTS,
            vm::function::FunctionField::Defaults,
        ),
        (
            compiler::FunctionInputs::KWDEFAULTS,
            vm::function::FunctionField::KwDefaults,
        ),
        (
            compiler::FunctionInputs::ANNOTATE,
            vm::function::FunctionField::Annotate,
        ),
        (
            compiler::FunctionInputs::TYPE_PARAMS,
            vm::function::FunctionField::TypeParams,
        ),
    ] {
        if spec.inputs.contains(flag) {
            if vm::function::init_input(&mut vm.rt, function, field, window[offset]).is_err() {
                return Value::ERR.to_bits();
            }
            offset += 1;
        }
    }
    let cells = spec.cells as usize;
    if cells != 0 {
        // The function is reachable from the native stack (conservatively scanned) across
        // the tuple's allocation.
        let Ok(closure) = tuple::from_slice(&mut vm.rt, &window[offset..offset + cells]) else {
            return Value::ERR.to_bits();
        };
        vm::function::init_field(&vm.rt, function, vm::function::FunctionField::Closure, closure);
    }
    function.value(&vm.rt).to_bits()
}

/// [`make_function`] with `vm::code::CLOSURE_SPEC`: the closure is the frame's shared
/// environment, which the trace holds in `closure` (a native-stack value: the conservative
/// scan keeps it alive). Out of line, for the other specs' registers.
#[inline(never)]
fn make_shared_function(
    vm: &mut VmThread,
    code: Gc<vm::code::Code>,
    parent: Gc<vm::function::Function>,
    closure: Value,
) -> u64 {
    let (globals, builtins) = (parent.globals(), parent.builtins());
    let function = match vm::function::try_new(vm, code, globals, builtins) {
        Some(function) => function,
        None => match vm::function::new(vm, code, globals, builtins) {
            Ok(function) => function,
            Err(_) => return Value::ERR.to_bits(),
        },
    };
    vm::function::init_field(&vm.rt, function, vm::function::FunctionField::Closure, closure);
    function.value(&vm.rt).to_bits()
}

/// `make_function` for an exit materialising a sunk `NEWFUNC`: the function, or `ERR` with the
/// exception pending.
///
/// # Safety
/// As [`make_function`].
pub(crate) unsafe fn make_function_at_exit(
    th: *mut Thread,
    code: Value,
    spec: i64,
    parent: Value,
    w0: Value,
    w1: Value,
) -> u64 {
    // SAFETY: caller contract.
    unsafe { make_function(th, code, spec, parent, w0, w1) }
}

/// # Safety
/// `th` is the published trace thread.
unsafe extern "C" fn alloc_cell(th: *mut Thread) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    let result = vm::cell::new(rt, Value::UNBOUND).map(|cell| cell.value(rt));
    allocated(rt, result)
}

/// # Safety
/// The arguments are a code constant, an exact function, and a tuple of closure cells.
unsafe extern "C" fn capture_function(th: *mut Thread, code: Value, parent: Value, closure: Value) -> u64 {
    // SAFETY: caller contract; the native frame roots all arguments over allocation.
    let vm = unsafe { VmThread::from_thread(th) };
    let code = Gc::<vm::code::Code>::downcast(code).expect("code constant");
    let parent = Gc::<vm::function::Function>::exact(parent).expect("frame function");
    let (globals, builtins) = (parent.globals(), parent.builtins());
    // As `make_function`: no docstring, no watcher and a granted object need no rooting.
    if let Some(function) = vm::function::try_new(vm, code, globals, builtins) {
        vm::function::init_field(&vm.rt, function, vm::function::FunctionField::Closure, closure);
        return function.value(&vm.rt).to_bits();
    }
    let result = vm::function::new(vm, code, globals, builtins).map(|function| {
        vm::function::init_field(&vm.rt, function, vm::function::FunctionField::Closure, closure);
        function.value(&vm.rt)
    });
    allocated(&mut vm.rt, result)
}

/// [`CONTEXT_ENTER`].
///
/// # Safety
/// `th` is the running thread with the trace's state published; `callee` is live.
unsafe extern "C" fn context_enter(th: *mut Thread, callee: Value) -> u64 {
    // SAFETY: caller contract.
    let vm = unsafe { VmThread::from_thread(th) };
    let entered = vm.context_hooks().and_then(|hooks| {
        let context = (hooks.target)(vm, callee)?;
        Some((hooks.enter)(vm, context))
    });
    entered.unwrap_or(Value::MISSING).to_bits()
}

/// [`CONTEXT_EXIT`].
///
/// # Safety
/// `th` is the running thread with the trace's state published; `previous` is live.
unsafe extern "C" fn context_exit(th: *mut Thread, previous: Value) {
    // SAFETY: caller contract.
    let vm = unsafe { VmThread::from_thread(th) };
    if let Some(hooks) = vm.context_hooks() {
        (hooks.exit)(vm, previous);
    }
}

/// [`TASK_STEP_PROBE`].
///
/// # Safety
/// `th` is the running thread with the trace's state published; the values are live.
unsafe extern "C" fn task_step_probe(
    th: *mut Thread,
    callee: Value,
    positional: Value,
    keywords: Value,
) -> u64 {
    // SAFETY: caller contract.
    let vm = unsafe { VmThread::from_thread(th) };
    vm.task_step_hooks()
        .and_then(|hooks| (hooks.probe)(vm, callee, positional, keywords))
        .map_or(Value::MISSING, |step| step.object.value())
        .to_bits()
}

/// [`TASK_STEP_ENTER`].
///
/// # Safety
/// As [`task_step_probe`].
unsafe extern "C" fn task_step_enter(
    th: *mut Thread,
    callee: Value,
    positional: Value,
    keywords: Value,
) -> u64 {
    // SAFETY: caller contract.
    let vm = unsafe { VmThread::from_thread(th) };
    let Some(hooks) = vm.task_step_hooks() else {
        return Value::MISSING.to_bits();
    };
    let Some(step) = (hooks.probe)(vm, callee, positional, keywords) else {
        return Value::MISSING.to_bits();
    };
    to_abi((hooks.enter)(vm, &step))
}

/// [`TASK_STEP_FINISH`].
///
/// # Safety
/// As [`task_step_probe`]; a task step this trace entered is running.
unsafe extern "C" fn task_step_finish(
    th: *mut Thread,
    previous: Value,
    value: Value,
    kind: i64,
) -> u64 {
    // SAFETY: caller contract.
    let vm = unsafe { VmThread::from_thread(th) };
    let end = if kind == 0 {
        generator::StepEnd::Yielded(value)
    } else {
        generator::StepEnd::Returned(value)
    };
    let finished = match vm.task_step_hooks() {
        Some(hooks) => (hooks.finish)(vm, previous, end),
        None => Err(vm.rt.raise(
            objects::Exc::SystemError,
            "x2: task step without asyncio hooks",
        )),
    };
    to_abi(finished.map(|()| Value::NONE))
}

/// [`NEW_FUNCTION`].
///
/// # Safety
/// As [`make_function`].
unsafe extern "C" fn new_function(
    th: *mut Thread,
    code: Value,
    spec: i64,
    parent: Value,
    w0: Value,
    w1: Value,
) -> u64 {
    // SAFETY: caller contract.
    let bits = unsafe { make_function(th, code, spec, parent, w0, w1) };
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    let made = rt.from_abi(bits);
    allocated(rt, made)
}

/// [`NEW_BUILTIN`].
///
/// # Safety
/// `th` is the running thread with the trace's state published; the values are live (the
/// unused argument is any value).
unsafe extern "C" fn new_builtin(
    th: *mut Thread,
    ty: Value,
    nargs: i64,
    a0: Value,
    a1: Value,
) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    // A native-stack array: the conservative scan keeps the arguments alive.
    let args = [a0, a1];
    let Some(args) = usize::try_from(nargs)
        .ok()
        .and_then(|count| args.get(..count))
    else {
        cold_path();
        return Value::MISSING.to_bits();
    };
    // The interpreter's `CALL_BUILTIN_TYPE` step: the class's direct constructor (`str(x)` is
    // `to_str(x)`), re-derived per call so a changed class takes the generic call.
    if let Some(class) = Gc::<Type>::downcast(ty)
        && let Some(construct) = objects::typeops::direct_construct(rt, class)
    {
        return to_abi(construct(rt, class, args));
    }
    to_abi(objects::call::call(rt, ty, args, Value::NONE))
}

/// [`DICT_SET`].
///
/// # Safety
/// `th` is the running thread with the trace's state published; the values are live.
unsafe extern "C" fn dict_set<const JS: bool>(th: *mut Thread, dict: Value, key: Value, value: Value) -> u64 {
    // SAFETY: caller contract. The recorder guards the dict implementation of __setitem__.
    let rt = unsafe { runtime(th) };
    let Some(dict) = Gc::<Dict>::downcast(dict).filter(|&dict| dict::watchers(dict) == 0) else {
        cold_path();
        return Value::MISSING.to_bits();
    };
    let store = if JS { dict::set_js_fast } else { dict::set_fast };
    match store(rt, dict, key, value) {
        None => {
            cold_path();
            Value::MISSING.to_bits()
        }
        Some(result) => unit_to_abi(result),
    }
}

/// [`RANGE_NEW`].
///
/// # Safety
/// `th` is the running thread with the trace's state published; the three values are ints
/// (the trace guards them), so no `__index__` runs.
unsafe extern "C" fn range_new(th: *mut Thread, start: Value, stop: Value, step: Value) -> u64 {
    if step.is_int() && step.as_int() == 0 {
        // `range()` raises for a zero step: the interpreter does that.
        return Value::MISSING.to_bits();
    }
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    let made = range::new(rt, start, stop, step);
    allocated(rt, made)
}

/// [`RANGE_ITER`].
///
/// # Safety
/// `th` is the running thread with the trace's state published; the parts are live.
unsafe extern "C" fn range_iter(th: *mut Thread, start: Value, stop: Value, step: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    match range::iter_small(rt, start, stop, step) {
        Some(made) => allocated(rt, made),
        None => Value::MISSING.to_bits(),
    }
}

/// True when `value` hashes and compares equal without Python: an immediate int or bool, a
/// float, an exact str or `None` (a [`CONSUMER_BUILD`] set item or dict key).
pub(crate) fn plain_key(value: Value) -> bool {
    value.is_int_or_bool()
        || value.is_float()
        || value.is_none()
        || Gc::<Str>::exact(value).is_some()
}

/// True when `sorted` orders `values` without Python: all immediate ints, bools and floats,
/// or all exact strs.
pub(crate) fn plain_sortable(values: &[Value]) -> bool {
    values
        .iter()
        .all(|value| value.is_int_or_bool() || value.is_float())
        || values
            .iter()
            .all(|&value| Gc::<Str>::exact(value).is_some())
}

/// True when `item` is an exact pair whose key is a [`plain_key`] (a [`BUILD_DICT`] item).
pub(crate) fn plain_pair(item: Value) -> bool {
    Gc::<Tuple>::exact(item).is_some_and(|pair| {
        tuple::len(pair) == 2
            && tuple::as_slice(&pair)
                .first()
                .is_some_and(|&key| plain_key(key))
    })
}

/// [`CONSUMER_BUILD`].
///
/// # Safety
/// `th` is the running thread with the trace's state published; `items` is live.
unsafe extern "C" fn consumer_build(th: *mut Thread, op: i64, items: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    let missing = Value::MISSING.to_bits();
    let Some(tuple) = Gc::<Tuple>::exact(items) else {
        return missing;
    };
    let values = tuple::as_slice(&tuple);
    let class = match op {
        BUILD_SORTED if plain_sortable(values) => {
            let made = list::from_slice(rt, values);
            let Ok(made) = made else {
                return allocated(rt, made);
            };
            let Some(sorted) = Gc::<List>::exact(made) else {
                return missing;
            };
            // Numbers or strs only: the sort compares without Python and cannot raise.
            let sorted = list::sort(rt, sorted, Value::NONE, false).map(|()| made);
            return allocated(rt, sorted);
        }
        BUILD_SET if values.iter().all(|&value| plain_key(value)) => BuiltinType::Set,
        BUILD_FROZENSET if values.iter().all(|&value| plain_key(value)) => BuiltinType::FrozenSet,
        BUILD_DICT if values.iter().all(|&item| plain_pair(item)) => BuiltinType::Dict,
        _ => return missing,
    };
    let class = rt.ty(class);
    let made = if let Some(construct) = objects::typeops::direct_construct(rt, class) {
        construct(rt, class, &[items])
    } else {
        let callee = class.value(rt);
        objects::call::call(rt, callee, &[items], Value::NONE)
    };
    allocated(rt, made)
}

/// [`NUM_BINARY`].
///
/// # Safety
/// `th` is the running thread with the trace's state published; `a` and `b` are exact
/// numbers (the trace guards them); `op` is a [`BinOp`] number.
unsafe extern "C" fn num_binary(th: *mut Thread, a: Value, b: Value, op: u32) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    let Some(&op) = BinOp::ALL.get(op as usize) else {
        return Value::MISSING.to_bits();
    };
    to_abi(number::binary_op(rt, op, a, b))
}

/// An allocation helper's result: the new object, or `MISSING` with the pending exception
/// (`MemoryError`) dropped, so the trace exits and the interpreter, re-executing the
/// allocating instruction, raises it itself. Any other exception panics.
fn allocated(rt: &mut Rt, result: PyResult<Value>) -> u64 {
    if let Ok(object) = result {
        return object.to_bits();
    }
    cold_path();
    // Any other failure is a helper bug: the trace would leave through this exit on every pass
    // while the interpreter succeeds (a decline checks its inputs and returns `MISSING`
    // before it can raise).
    assert!(
        rt.pending_matches(objects::Exc::MemoryError),
        "an allocating trace helper raised {} instead of declining",
        rt.exception_class().map_or_else(|| "nothing".to_owned(), |class| class.display_name().to_string()),
    );
    rt.clear_exception();
    Value::MISSING.to_bits()
}

/// [`ALLOC_BIGINT`].
///
/// # Safety
/// As [`alloc_tuple`]; `class` is the address of a live integer-layout type.
unsafe extern "C" fn alloc_bigint(th: *mut Thread, class: *mut GcHeader) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    let Some(class) = NonNull::new(class) else {
        return Value::MISSING.to_bits();
    };
    // SAFETY: caller contract: the address of a live type object.
    let class = unsafe { Gc::<Type>::from_header(class) };
    let result = objects::int::new_zero_inline(rt, class);
    allocated(rt, result)
}

/// [`NEW_METHOD`].
///
/// # Safety
/// As [`alloc_tuple`]; both arguments are live Python values.
unsafe extern "C" fn new_method(th: *mut Thread, function: Value, receiver: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    let result = descr::new_bound_method(rt, function, receiver);
    allocated(rt, result)
}

/// Slow path of `NEWCOMPACTDICT`. The allocation is fully traceable before returning to the trace.
///
/// # Safety
/// `th` is published; the trace roots the prepared literal template.
unsafe extern "C" fn alloc_compact_dict(th: *mut Thread, template: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    let frozen = Gc::<dict::FrozenDict>::downcast(template).expect("literal template");
    let result = dict::blank_literal(rt, frozen);
    allocated(rt, result)
}

/// [`ALLOC_DICT_FIELDS`].
///
/// # Safety
/// `th` is published and `pairs` addresses `count` initialized key/value pairs on
/// the conservatively scanned native stack. Every key is an exact str.
unsafe extern "C" fn alloc_dict_fields(th: *mut Thread, pairs: *const [Value; 2], count: usize) -> u64 {
    // SAFETY: the verified recipe and the backends establish the window and runtime contracts.
    let (rt, pairs) = unsafe { (runtime(th), slice::from_raw_parts(pairs, count)) };
    let result = (|| {
        let mapping = dict::new(rt)?;
        let target = Gc::<Dict>::exact(mapping).expect("exact new dict");
        for &[key, value] in pairs {
            dict::setitem(rt, target, key, value)?;
        }
        Ok(mapping)
    })();
    allocated(rt, result)
}

/// [`ALLOC_TUPLE`].
///
/// # Safety
/// `th` is the running thread with the trace's state published; the trace's live
/// references are in callee-saved registers or its spill area (conservatively scanned).
unsafe extern "C" fn alloc_tuple(th: *mut Thread, length: i64) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    let Ok(length) = usize::try_from(length) else {
        return Value::MISSING.to_bits();
    };
    let result = tuple::new_uninitialized(rt, length).map(|items| items.value(rt));
    allocated(rt, result)
}

/// `None` items to copy into a new list (a constant: nothing to root).
static NONES: [Value; 64] = [Value::NONE; 64];

/// [`ALLOC_LIST`].
///
/// # Safety
/// As [`alloc_tuple`].
unsafe extern "C" fn alloc_list(th: *mut Thread, length: i64) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    let Ok(length) = usize::try_from(length) else {
        return Value::MISSING.to_bits();
    };
    let first = length.min(NONES.len());
    let result = list::from_slice(rt, &NONES[..first]).and_then(|value| {
        if let Some(items) = Gc::<List>::exact(value) {
            // The list roots itself through the conservative scan of this frame.
            for _ in first..length {
                list::append(rt, items, Value::NONE)?;
            }
        }
        Ok(value)
    });
    allocated(rt, result)
}

/// [`ALLOC_OBJECT`].
///
/// # Safety
/// As [`alloc_tuple`]; `class` is the address of the trace's `KOBJ` class (a type object,
/// rooted by the trace).
unsafe extern "C" fn alloc_object(th: *mut Thread, class: *mut GcHeader, slots: i64) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    let (Some(class), Ok(slots)) = (NonNull::new(class), u32::try_from(slots)) else {
        return Value::MISSING.to_bits();
    };
    // SAFETY: caller contract: the address of a live type object.
    let class = unsafe { Gc::<Type>::from_header(class) };
    if u32::from(instance::capacity(rt, class)) < slots {
        return Value::MISSING.to_bits();
    }
    let result = instance::new(rt, class);
    if let Ok(object) = result {
        for index in 0..slots {
            // Appends within the capacity just checked: binds slot `index`.
            instance::set_inline_value(rt, object, index, Value::NONE);
        }
    }
    allocated(rt, result)
}

/// [`LIST_APPEND`].
///
/// # Safety
/// `th` is the running thread with the trace's state published; the values are live.
unsafe extern "C" fn list_append(th: *mut Thread, items: Value, item: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    let Some(items) = Gc::<List>::exact(items) else {
        cold_path();
        return Value::MISSING.to_bits();
    };
    unit_to_abi(list::append(rt, items, item))
}

/// [`GETATTR`].
///
/// # Safety
/// `th` is the running thread with the trace's state published; the values are live.
unsafe extern "C" fn getattr(th: *mut Thread, object: Value, name: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    to_abi(attribute::getattr(rt, object, name))
}

/// [`SETATTR`].
///
/// # Safety
/// As [`getattr`].
unsafe extern "C" fn setattr(th: *mut Thread, object: Value, name: Value, value: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    unit_to_abi(attribute::setattr(rt, object, name, value))
}

/// [`GETITEM`].
///
/// # Safety
/// As [`getattr`].
unsafe extern "C" fn getitem(th: *mut Thread, object: Value, key: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    to_abi(container::getitem(rt, object, key))
}

/// [`SETITEM`].
///
/// # Safety
/// As [`getattr`].
unsafe extern "C" fn setitem(th: *mut Thread, object: Value, key: Value, value: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    unit_to_abi(container::setitem(rt, object, key, value))
}

/// [`ITER_NEXT`].
///
/// # Safety
/// As [`getattr`].
unsafe extern "C" fn iter_next(th: *mut Thread, iterator: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    lookup_to_abi(container::next(rt, iterator))
}

/// [`CALL`].
///
/// # Safety
/// As [`getattr`]; `args` points at `nargs` live values in the published frame (rooted by
/// it) and `kwnames` is `None` or a tuple naming the last of them.
unsafe extern "C" fn call_value(
    th: *mut Thread,
    callee: Value,
    args: *const Value,
    nargs: i64,
    kwnames: Value,
) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    let count = usize::try_from(nargs).unwrap_or(0);
    // SAFETY: caller contract: `count` initialised values in the frame, which outlives the
    // call and is not written by it.
    let args = unsafe { slice::from_raw_parts(args, count) };
    to_abi(objects::call::call(rt, callee, args, kwnames))
}

/// [`SET_ADD`].
///
/// # Safety
/// `th` is the running thread with the trace's state published; the values are live.
unsafe extern "C" fn set_add(th: *mut Thread, target: Value, item: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    let target = Gc::<set::Set>::downcast(target).filter(|_| rt.is_exact(target, BuiltinType::Set));
    match target.and_then(|target| set::add_fast(rt, target, item)) {
        Some(added) => unit_to_abi(added),
        None => Value::MISSING.to_bits(),
    }
}

/// [`DICT_DEL`].
///
/// # Safety
/// As [`set_add`].
unsafe extern "C" fn dict_del(th: *mut Thread, target: Value, key: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    // (A watched dict's callbacks could run Python: `STORE_DICT` promises none.)
    let Some(target) = Gc::<Dict>::exact(target).filter(|&dict| dict::watchers(dict) == 0) else {
        return Value::MISSING.to_bits();
    };
    // Present and located without Python: removed by the same probe.
    match dict::remove_fast(rt, target, key) {
        Some(true) => Value::NONE.to_bits(),
        Some(false) | None => Value::MISSING.to_bits(),
    }
}

/// [`CONTAINS`].
///
/// # Safety
/// `th` is the running thread; the values are live.
unsafe extern "C" fn contains(th: *mut Thread, item: Value, container: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    // The interpreter's inline first probe (exact set, int or str key) decides most tests
    // with one hash and one slot read; the full probe only on a collision or deleted slot.
    let found =
        set::probe_first(rt, container, item).or_else(|| contains_leaf(rt, item, container));
    membership_bits(found)
}

/// `item in container` when no Python can run to decide it, else `None`.
///
/// A dict with the original contains slot, an exact set or frozenset probed without Python, or a list or tuple whose
/// items are each identical to `item` or compare to it as builtin scalars (int, float, exact
/// str, `None`).
pub fn contains_leaf(rt: &Rt, item: Value, container: Value) -> Option<bool> {
    if let Some(mapping) = Gc::<Dict>::exact(container)
        .or_else(|| dict::base_slot(rt, container, objects::Slot::Contains))
    {
        return dict::lookup_fast(rt, mapping, item).map(|found| found.is_some());
    }
    if let Some(found) = set::lookup_fast(rt, container, item) {
        return Some(found);
    }
    sequence_position(container, item, 0, i64::MAX).map(|index| index.is_some())
}

/// Looks for the first Python-equal item in the requested bounds of an exact list or tuple.
/// The outer `None` means a comparison needs Python; no callback or mutation has occurred.
fn sequence_position(
    container: Value,
    item: Value,
    start: i64,
    stop: i64,
) -> Option<Option<usize>> {
    fn scan(items: &[Value], item: Value, start: i64, stop: i64) -> Option<Option<usize>> {
        let len = i64::try_from(items.len()).ok()?;
        let bound = |n: i64| {
            (if n < 0 { (len + n).max(0) } else { n.min(len) }) as usize
        };
        let start = bound(start);
        let stop = bound(stop);
        for (index, &candidate) in items[start.min(stop)..stop].iter().enumerate() {
            if scalar_eq(candidate, item)? {
                return Some(Some(start + index));
            }
        }
        Some(None)
    }

    if let Some(list) = Gc::<List>::exact(container) {
        // SAFETY: the caller holds the GIL, and scan neither calls Python nor mutates the list.
        return scan(unsafe { list::items_slice(&list) }, item, start, stop);
    }
    let tuple = Gc::<Tuple>::exact(container)?;
    scan(tuple::as_slice(&tuple), item, start, stop)
}

/// Returns only an observed hit. Missing items go to the interpreter for the exact exception.
pub(crate) fn index_leaf(container: Value, item: Value, start: Value, stop: Value) -> Option<Value> {
    let bound = |value: Value, default| {
        if value.is_missing() {
            Some(default)
        } else if value.is_int_or_bool() {
            Some(value.as_int())
        } else {
            None
        }
    };
    let container = if matches!(container.kind(), Kind::List | Kind::Tuple) {
        container
    } else {
        let NativeEntry::Bound { def, bound } = descr::native_entry(container)? else {
            return None;
        };
        if def.intrinsic != Some(objects::Intrinsic::SequenceIndex) {
            return None;
        }
        bound
    };
    let index = sequence_position(container, item, bound(start, 0)?, bound(stop, i64::MAX)?)??;
    Value::int(i64::try_from(index).ok()?)
}

/// [`SEQ_INDEX`].
extern "C" fn seq_index(container: Value, item: Value, start: Value, stop: Value) -> u64 {
    index_leaf(container, item, start, stop)
        .unwrap_or(Value::MISSING)
        .to_bits()
}

/// The category of a builtin scalar whose equality runs no Python.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Scalar {
    /// An int or bool (immediate).
    Int,
    /// A float.
    Float,
    /// An exact str.
    Str,
    /// `None`.
    None,
}

/// The [`Scalar`] category of `value`, if it has one.
const fn scalar(value: Value) -> Option<Scalar> {
    match value.kind() {
        Kind::Int | Kind::Bool => Some(Scalar::Int),
        Kind::Float => Some(Scalar::Float),
        Kind::Str => Some(Scalar::Str),
        Kind::None => Some(Scalar::None),
        _ => None,
    }
}

/// `a == b` when both are builtin scalars whose comparison runs no Python.
///
/// Called after the identity test `in` makes first; `None` otherwise (an int against a float
/// included, which needs the exact mixed comparison).
fn scalar_eq(a: Value, b: Value) -> Option<bool> {
    if a == b {
        return Some(true);
    }
    match (scalar(a)?, scalar(b)?) {
        (Scalar::Int, Scalar::Int) => Some(a.int_eq(b)),
        (Scalar::Float, Scalar::Float) => Some(a.as_f64() == b.as_f64()),
        (Scalar::Str, Scalar::Str) => Some(string::eq(Gc::<Str>::exact(a)?, Gc::<Str>::exact(b)?)),
        (Scalar::Int, Scalar::Float) | (Scalar::Float, Scalar::Int) => None,
        _ => Some(false),
    }
}

/// [`STR_CONCAT`].
///
/// # Safety
/// `th` is the running thread with the trace's state published; `a` and `b` are exact strs
/// (the trace guards them).
unsafe extern "C" fn str_concat(th: *mut Thread, a: Value, b: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    match (Gc::<Str>::exact(a), Gc::<Str>::exact(b)) {
        (Some(a), Some(b)) => to_abi(string::concat(rt, a, b)),
        _ => Value::MISSING.to_bits(),
    }
}

/// True for the values whose formatting runs no Python: ints, big ints, floats, exact strs,
/// bools and `None`.
pub const fn formats_natively(value: Value) -> bool {
    matches!(
        value.kind(),
        Kind::Int | Kind::BigInt | Kind::Float | Kind::Str | Kind::Bool | Kind::None
    )
}

/// [`FORMAT`].
///
/// # Safety
/// `th` is the running thread with the trace's state published; `value` formats natively
/// (the trace guards its kind) and `spec` is an exact str or `UNBOUND`.
unsafe extern "C" fn format_value(
    th: *mut Thread,
    value: Value,
    spec: Value,
    conversion: u32,
) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    if !formats_natively(value) || conversion > 3 {
        return Value::MISSING.to_bits();
    }
    to_abi(format::format_value(rt, value, spec, conversion))
}

/// True for the builtin iterators whose next body reads only builtin containers.
pub fn is_leaf_iterator(rt: &Rt, iterator: Value) -> bool {
    [
        BuiltinType::ListIterator,
        BuiltinType::TupleIterator,
        BuiltinType::RangeIterator,
        BuiltinType::LongRangeIterator,
        BuiltinType::StrAsciiIterator,
        BuiltinType::StrIterator,
        BuiltinType::BytesIterator,
        BuiltinType::DictKeyIterator,
        BuiltinType::DictValueIterator,
        BuiltinType::DictItemIterator,
        BuiltinType::SetIterator,
    ]
    .into_iter()
    .any(|ty| rt.is_exact(iterator, ty))
}

/// True for an exact `enumerate` or `zip` (the builtin types with a row writer) whose
/// sources (instance field 0: the iterator, or zip's tuple of them) are leaf iterators.
pub fn is_leaf_row_iterator(rt: &Rt, iterator: Value) -> bool {
    // A row writer on an instance is `enumerate`/`zip` (field 0 the source); other families
    // (the dict item iterator) have their own layouts.
    let instance = objects::family_of(iterator) == Some(abi::ObjKind::Instance);
    if !instance || rt.type_of(iterator).iternext_into.get().is_none() {
        return false;
    }
    let Some(source) = rt.fields(iterator).map(|fields| fields.get(0)) else {
        return false;
    };
    match Gc::<Tuple>::exact(source) {
        Some(sources) => tuple::as_slice(&sources)
            .iter()
            .all(|&it| is_leaf_iterator(rt, it)),
        None => is_leaf_iterator(rt, source),
    }
}

/// [`ITER_NEXT_LEAF`].
///
/// # Safety
/// `th` is the running thread with the trace's state published; `iterator` is live.
unsafe extern "C" fn iter_next_leaf(th: *mut Thread, iterator: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    if !is_leaf_row_iterator(rt, iterator) {
        return Value::MISSING.to_bits();
    }
    lookup_to_abi(container::next(rt, iterator))
}

/// [`CALL_PYTHON`].
///
/// # Safety
/// `th` is the running thread with the trace's state published; the values are live (the
/// unused arguments are any value).
unsafe extern "C" fn call_python(
    th: *mut Thread,
    callable: Value,
    nargs: i64,
    a0: Value,
    a1: Value,
    a2: Value,
) -> u64 {
    // SAFETY: caller contract: the running thread of a live `VmThread`, borrowed only here.
    let vm = unsafe { VmThread::from_thread(th) };
    // A native-stack array: the conservative scan keeps the arguments alive.
    let args = [a0, a1, a2];
    let Some(args) = usize::try_from(nargs)
        .ok()
        .and_then(|count| args.get(..count))
    else {
        cold_path();
        return Value::MISSING.to_bits();
    };
    // An exact Python function's frame is pushed straight onto the value stack and run
    // (`vm::call::call_python`), without the generic call protocol's dispatch.
    to_abi(vm::call::call_value(vm, callable, args, Value::NONE))
}

/// [`CALL_PYTHON_ARGS`].
///
/// # Safety
/// As [`call_python`]; `args` is an exact tuple, `kwnames` `None` or a tuple of str naming
/// its last values.
unsafe extern "C" fn call_python_args(
    th: *mut Thread,
    callable: Value,
    args: Value,
    kwnames: Value,
) -> u64 {
    // SAFETY: caller contract: the running thread of a live `VmThread`, borrowed only here.
    let vm = unsafe { VmThread::from_thread(th) };
    let Some(args) = Gc::<Tuple>::exact(args) else {
        return Value::MISSING.to_bits();
    };
    to_abi(vm::call::call_value(
        vm,
        callable,
        tuple::as_slice(&args),
        kwnames,
    ))
}

/// [`STR_ITEM`].
///
/// # Safety
/// `th` is the running thread; the values are live.
unsafe extern "C" fn str_item(th: *mut Thread, text: Value, index: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    let (Some(text), true) = (Gc::<Str>::exact(text), index.is_int()) else {
        return Value::MISSING.to_bits();
    };
    let len = string::len(text);
    let index = index.as_int();
    let position = if index < 0 {
        i64::try_from(len)
            .ok()
            .and_then(|len| usize::try_from(index + len).ok())
    } else {
        usize::try_from(index).ok()
    };
    position
        .and_then(|position| string::char_at(rt, text, position))
        .unwrap_or(Value::MISSING)
        .to_bits()
}

/// [`ORD`].
extern "C" fn ord(text: Value) -> u64 {
    Gc::<Str>::exact(text)
        .and_then(string::single_code_point)
        .and_then(|point| Value::int(i64::from(point)))
        .unwrap_or(Value::MISSING)
        .to_bits()
}

/// [`STR_SPLIT_COUNT`]. Reads only the immutable string.
extern "C" fn str_split_count(text: Value, upper: i64) -> i64 {
    let Some(text) = Gc::<Str>::exact(text) else {
        return -1;
    };
    if upper != 0 && !string::is_ascii(text) {
        return -1;
    }
    i64::try_from(string::split_word_count(text)).unwrap_or(-1)
}

/// [`STR_SPLIT_JOIN`].
///
/// # Safety
/// `th` is the running thread with the trace's state published; `replace` is the rooted
/// `str.replace` descriptor and the operands are live.
unsafe extern "C" fn str_split_join(
    th: *mut Thread,
    replace: Value,
    text: Value,
    old: Value,
    new: Value,
    units: i64,
) -> u64 {
    let fits = |value: Value| {
        Gc::<Str>::exact(value).is_some_and(|text| units == 0 || string::narrow_units(&text).is_some())
    };
    let needle = Gc::<Str>::exact(old).is_some_and(|needle| string::len(needle) != 0);
    if !(needle && fits(text) && fits(old) && fits(new)) {
        return Value::MISSING.to_bits();
    }
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    // A native-stack array: the conservative scan keeps the operands alive.
    let args = [text, old, new];
    match objects::call::call(rt, replace, &args, Value::NONE) {
        Ok(result) => result.to_bits(),
        Err(_) => {
            rt.clear_exception();
            Value::MISSING.to_bits()
        }
    }
}

/// [`STR_UTF8_LEN`]; the recorder also folds a known text with it.
pub(crate) extern "C" fn str_utf8_len(text: Value) -> i64 {
    let Some(text) = Gc::<Str>::exact(text) else {
        return -1;
    };
    let total = if string::is_ascii(text) {
        string::len(text)
    } else if let Some(units) = string::narrow_units(&text) {
        units.len() + units.iter().filter(|&&unit| unit >= 0x80).count()
    } else {
        let mut total = 0;
        for point in string::code_points(text) {
            total += match point {
                0..0x80 => 1,
                0x80..0x800 => 2,
                0xD800..0xE000 => return -1,
                0x800..0x1_0000 => 3,
                _ => 4,
            };
        }
        total
    };
    i64::try_from(total).unwrap_or(-1)
}

/// [`LIST_ITEMS_MATCH`]. Identity of every element, not Python equality. A same-length
/// mutation, including a store emitted directly by compiled code, is visible here.
extern "C" fn list_items_match(items: Value, expected: Value) -> i64 {
    let (Some(items), Some(expected)) = (Gc::<List>::exact(items), Gc::<Tuple>::exact(expected))
    else {
        return 0;
    };
    // SAFETY: neither this comparison of Value bits nor the tuple access runs Python or
    // touches the list.
    i64::from(unsafe { list::items_slice(&items) } == tuple::as_slice(&expected))
}

/// [`BISECT_SCALAR`]: the float-only probes, and when a probe meets an int, a tail call to
/// [`bisect_numbers`], so a float table's search keeps a leaf function without a frame.
extern "C" fn bisect_scalar(sequence: Value, item: f64, right: i64) -> i64 {
    with_sequence_items(sequence, |items| match float::bisect_floats(items, item, right != 0) {
        Some(index) => i64::try_from(index).unwrap_or(-1),
        None => bisect_numbers(sequence, item, right),
    })
}

/// [`bisect_scalar`] of a table holding ints ([`float::bisect_numbers`]).
#[cold]
#[inline(never)]
extern "C" fn bisect_numbers(sequence: Value, item: f64, right: i64) -> i64 {
    with_sequence_items(sequence, |items| {
        float::bisect_numbers(items, item, right != 0)
            .and_then(|index| i64::try_from(index).ok())
            .unwrap_or(-1)
    })
}

/// `search` of the items of the exact list or tuple `sequence`; -1 for any other sequence.
#[inline(always)]
fn with_sequence_items(sequence: Value, search: impl FnOnce(&[Value]) -> i64) -> i64 {
    // One search over either sequence's items, so its code is inlined once.
    let (held_list, held_tuple);
    let items = if let Some(items) = Gc::<List>::exact(sequence) {
        held_list = items;
        // SAFETY: the search runs no Python and does not touch the list.
        unsafe { list::items_slice(&held_list) }
    } else if let Some(items) = Gc::<Tuple>::exact(sequence) {
        held_tuple = items;
        tuple::as_slice(&held_tuple)
    } else {
        return -1;
    };
    search(items)
}

/// [`STR_COPY`].
///
/// # Safety
/// `th` is the running thread with the trace's state published; `template` is rooted.
unsafe extern "C" fn str_copy(th: *mut Thread, template: Value) -> u64 {
    let Some(template) = Gc::<Str>::exact(template) else {
        return Value::MISSING.to_bits();
    };
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    let result = string::fresh_copy(rt, template);
    allocated(rt, result)
}

/// Exit at the current instruction if native allocation elision would be observable.
///
/// # Errors
/// The trace or its guard snapshot is full.
pub fn guard_unobserved_allocs(rec: &mut Recorder) -> RecResult<()> {
    // SAFETY: the recorder's thread is paused at this instruction. Its shared runtime
    // (and thus its heap) stays at its final address for every trace compiled against it.
    let rt = unsafe { Rt::from_thread_ref(rec.st().th) };
    let address = ir_ok(rec.ir().kptr(rt.heap().alloc_observed_addr() as u64))?;
    // Only guest code installs an observer (`tracemalloc.start`), and inside a trace guest
    // code runs at `CALLG` and helpers with `Effects::PYTHON` alone (a poll leaves the trace,
    // a collection queues finalizers for the next poll): `XLOAD_GUEST` lets the load, and so
    // the guard, of an elision site cover the following sites up to the next such call.
    let active = rec.emit(
        IrOp::XLOAD,
        IrType::U8,
        address.0,
        crate::ir::ops::XLOAD_GUEST,
    )?;
    let zero = ir_ok(rec.ir().k32(IrType::U8, 0))?;
    rec.guard(IrOp::EQ, active, zero)
}

/// Most items [`STR_JOIN`] joins.
pub const JOIN_MAX: usize = 8;

/// [`STR_JOIN`].
///
/// # Safety
/// `th` is the running thread with the trace's state published; the values are live.
unsafe extern "C" fn str_join(th: *mut Thread, separator: Value, items: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    let missing = Value::MISSING.to_bits();
    if Gc::<Str>::exact(separator).is_none() {
        cold_path();
        return missing;
    }
    let mut parts = [Value::NONE; 2 * JOIN_MAX];
    let mut count = 0;
    let mut push = |item: Value| {
        if Gc::<Str>::exact(item).is_none() || count + 2 > parts.len() {
            cold_path();
            return false;
        }
        if count != 0 {
            parts[count] = separator;
            count += 1;
        }
        parts[count] = item;
        count += 1;
        true
    };
    let all = if let Some(tuple) = Gc::<Tuple>::exact(items) {
        tuple::as_slice(&tuple).iter().all(|&item| push(item))
    } else if let Some(list) = Gc::<List>::exact(items) {
        (0..list::len(list)).all(|index| list::item_at(list, index).is_some_and(&mut push))
    } else {
        cold_path();
        false
    };
    if !all {
        cold_path();
        return missing;
    }
    if count == 0 {
        return rt.shared().consts.empty_str.to_bits();
    }
    // `build_str` of one part copies it to an exact str: the same as `join` of one item.
    to_abi(format::build_str(rt, &parts[..count]))
}

/// True when `template % args` formats without Python: an exact str template, and `args`
/// a value or an exact tuple of values that format natively ([`formats_natively`]).
pub fn percent_leaf(template: Value, args: Value) -> bool {
    if Gc::<Str>::exact(template).is_none() {
        return false;
    }
    match Gc::<Tuple>::exact(args) {
        Some(items) => tuple::as_slice(&items)
            .iter()
            .all(|&item| formats_natively(item)),
        None => formats_natively(args),
    }
}

/// [`STR_MOD`].
///
/// # Safety
/// `th` is the running thread with the trace's state published; the values are live.
unsafe extern "C" fn str_mod(th: *mut Thread, template: Value, args: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { runtime(th) };
    match Gc::<Str>::exact(template) {
        Some(text) if percent_leaf(template, args) => to_abi(format::percent_str(rt, text, args)),
        _ => Value::MISSING.to_bits(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_helper_names_are_unique() {
        let mut seen = std::collections::HashMap::new();
        for info in &table()[..HELPER_COUNT] {
            assert!(
                seen.insert(info.name, ()).is_none(),
                "helpers share the name `{}`",
                info.name
            );
        }
    }

    #[test]
    fn table_rows_match_their_ids() {
        let names = [
            (STEP, "step"),
            (BARRIER, "barrier"),
            (FLT_FLOORDIV, "flt_floordiv"),
            (FLT_MOD, "flt_mod"),
            (FLT_POW, "flt_pow"),
            (SIN, "sin"),
            (COS, "cos"),
            (DICT_GET, "dict_get"),
            (DICT_SET, "dict_set"),
            (RANGE_NEW, "range_new"),
            (NUM_BINARY, "num_binary"),
            (ALLOC_TUPLE, "alloc_tuple"),
            (LIST_APPEND, "list_append"),
            (GETATTR, "getattr"),
            (SETATTR, "setattr"),
            (GETITEM, "getitem"),
            (SETITEM, "setitem"),
            (ITER_NEXT, "iter_next"),
            (CALL, "call"),
            (SET_ADD, "set_add"),
            (DICT_DEL, "dict_del"),
            (CONTAINS, "contains"),
            (STR_CONCAT, "str_concat"),
            (FORMAT, "format"),
            (ITER_NEXT_LEAF, "iter_next_leaf"),
            (ALLOC_LIST, "alloc_list"),
            (ALLOC_OBJECT, "alloc_object"),
            (CALL_PYTHON, "call_python"),
            (CALL_PYTHON_ARGS, "call_python_args"),
            (STR_ITEM, "str_item"),
            (ORD, "ord"),
            (SET_CONTAINS, "set_contains"),
            (STR_JOIN, "str_join"),
            (STR_MOD, "str_mod"),
            (GEN_NEXT, "gen_next"),
            (DICT_LOOKUP, "dict_lookup"),
            (FEED, "feed"),
            (NEW_BUILTIN, "new_builtin"),
            (STR_EQ, "str_eq"),
            (STR_NEXT, "str_next"),
            (NEW_ITER, "new_iter"),
            (CONTAINER_NEXT, "container_next"),
            (NEW_DICT, "new_dict"),
            (SLICE_GET, "slice_get"),
            (LIST_SET_SLICE, "list_set_slice"),
            (NEW_SLICE, "new_slice"),
            (ITEM_SLICE, "item_slice"),
            (NATIVE_METHOD, "native_method"),
            (MAKE_FUNCTION, "make_function"),
            (GLOBAL_LOOKUP, "global_lookup"),
            (SET_REMOVE, "set_remove"),
            (SLICE_REV, "slice_rev"),
            (LIST_REVERSE_RANGE, "list_reverse_range"),
            (SLICE_REV_BY, "slice_rev_by"),
            (NUM_ARITH, "num_arith"),
            (NUM_COMPARE, "num_compare"),
            (BOX_WIDE, "box_wide"),
            (EXC_SWAP, "exc_swap"),
            (EXC_SET, "exc_set"),
            (RAISE_CAUGHT, "raise_caught"),
            (RAISED_BY, "raised_by"),
            (STR_BUILD, "str_build"),
            (STR_JOIN_ITEMS, "str_join_items"),
            (RAISE_THROUGH, "raise_through"),
            (NEW_DIRECT, "new_direct"),
            (GETSET_GET, "getset_get"),
            (DICT_MERGE_STR, "dict_merge_str"),
            (LIST_EXTEND, "list_extend"),
            (FORMAT_SPEC, "format_spec"),
            (STR_PLAN, "str_plan"),
            (FEED_FLOAT_SUM, "feed_float_sum"),
            (GEN_NEW, "gen_new"),
            (GEN_PUSH, "gen_push"),
            (GEN_RETIRE, "gen_retire"),
            (UNBOX_WIDE, "unbox_wide"),
            (LIST_CONCAT, "list_concat"),
            (FEED_INT_SUM, "feed_int_sum"),
            (STR_SPLIT_COUNT, "str_split_count"),
            (STR_PLAN_LEN, "str_plan_len"),
            (LIST_ITEMS_MATCH, "list_items_match"),
            (STR_COPY, "str_copy"),
            (ALLOC_COMPACT_DICT, "alloc_compact_dict"),
            (GEN_WITHDRAW, "gen_withdraw"),
            (SEQ_FOLD, "seq_fold"),
            (LIST_BARRIER, "list_barrier"),
            (DICT_BARRIER, "dict_barrier"),
            (DICT_ITER_NEXT, "dict_iter_next"),
            (AWAIT_ITER, "await_iter"),
            (NATIVE_SEND_READY, "native_send_ready"),
            (POW, "pow"),
            (AGEN_HOOKS, "agen_hooks"),
            (AGEN_EXHAUSTED, "agen_exhausted"),
            (GEN_REGISTER, "gen_register"),
            (AWAIT_READY, "await_ready"),
            (RANGE_ITER, "range_iter"),
            (CONSUMER_BUILD, "consumer_build"),
            (TRACE_NATIVE, "trace_native"),
            (BYTES_EQ, "bytes_eq"),
            (BYTES_ADD, "bytes_add"),
            (NEXT_FAST, "next_fast"),
            (TYPE_OF, "type_of"),
            (ATTR_LOOKUP, "attr_lookup"),
            (ATTR_REPLACE, "attr_replace"),
            (ATTR_FIELD, "attr_field"),
            (ATTR_FIELD_SET, "attr_field_set"),
            (LOCK_ENTER, "lock_enter"),
            (NEW_FUNCTION, "new_function"),
            (CONTEXT_ENTER, "context_enter"),
            (CONTEXT_EXIT, "context_exit"),
            (TASK_STEP_PROBE, "task_step_probe"),
            (TASK_STEP_ENTER, "task_step_enter"),
            (TASK_STEP_FINISH, "task_step_finish"),
            (BISECT_SCALAR, "bisect_scalar"),
            (HALF_POW, "half_pow"),
            (TRACE_FOREIGN, "trace_foreign"),
            (TRACING_OFF, "tracing_off"),
            (TRACE_CDIRECT, "trace_cdirect"),
            (JS_TO_INT32, "js_to_int32"),
            (JS_FMOD, "js_fmod"),
            (JS_POW, "js_pow"),
            (JS_TO_STRING, "js_to_string"),
            (NEW_METHOD, "new_method"),
            (MAP_SUM, "map_sum"),
            (ALLOC_DICT_FIELDS, "alloc_dict_fields"),
            (SEQ_INDEX, "seq_index"),
            (BYTES_SLICE_ADD, "bytes_slice_add"),
            (LIST_FILL_SLICE, "list_fill_slice"),
            (LIST_REPEAT, "list_repeat"),
            (STR_PLAN_WRITE, "str_plan_write"),
            (EXC_PENDING, "exc_pending"),
            (JS_BIGINT_BINARY, "js_bigint_binary"),
            (ALLOC_BIGINT, "alloc_bigint"),
            (JS_BIGINT_UNARY, "js_bigint_unary"),
            (JS_BIGINT_COMPARE, "js_bigint_compare"),
            (STR_COMPARE, "str_compare"),
            (JS_STR_COMPARE, "js_str_compare"),
            (STR_EQ_FOLD, "str_eq_fold"),
            (STR_EQ_SLICE, "str_eq_slice"),
            (STR_SPLIT_JOIN, "str_split_join"),
            (STR_UTF8_LEN, "str_utf8_len"),
            (ALLOC_CELL, "alloc_cell"),
            (CAPTURE_FUNCTION, "capture_function"),
            (TRACE_NATIVE_DIRECT, "trace_native_direct"),
            (JS_BIGINT_MULMOD, "js_bigint_mulmod"),
            (FMA, "fma"),
            (BUFFER_AT, "buffer_at"),
            (BUFFER_LEN, "buffer_len"),
        ];
        assert_eq!(names.len(), CORE_COUNT, "every common helper has an id");
        for (id, name) in names {
            let row = info(id);
            assert_eq!(row.name, name, "row {}", id.0);
            assert_ne!(row.addr, 0, "{name} has an entry point");
        }
    }

    #[test]
    fn raising_helpers_can_return_the_error_sentinel() {
        for row in &table()[..HELPER_COUNT] {
            if row.effects.contains(Effects::RAISE) {
                assert_eq!(row.ret, IrType::VAL, "{} needs a Value result for ERRCHK", row.name);
            }
        }
    }

    #[test]
    fn effects_select_the_call_ops() {
        assert_eq!(info(FLT_MOD).effects.call_op(), IrOp::CALLN, "pure");
        assert_eq!(info(DICT_GET).effects.call_op(), IrOp::CALLL, "load only");
        assert_eq!(info(FLT_POW).effects.call_op(), IrOp::CALLA, "allocates");
        assert_eq!(info(DICT_SET).effects.call_op(), IrOp::CALLS, "stores");
        assert_eq!(info(GETATTR).effects.call_op(), IrOp::CALLS, "runs Python");
        assert_eq!(info(SIN).ir_args(), 1, "no thread");
        assert_eq!(info(CALL).ir_args(), 4, "thread not counted");
        assert_eq!(info(JS_TO_INT32).effects.call_op(), IrOp::CALLN, "pure");
        assert_eq!(info(JS_FMOD).effects.call_op(), IrOp::CALLN, "pure");
        assert_eq!(info(JS_POW).effects.call_op(), IrOp::CALLN, "pure");
        assert_eq!(info(JS_TO_STRING).effects.call_op(), IrOp::CALLA, "allocates");
    }

    #[test]
    fn js_number_helpers_follow_ecmascript() {
        assert_eq!(js_to_int32(4_294_967_296.0 + 5.0), 5, "wraps modulo 2**32");
        assert_eq!(js_to_int32(2_147_483_648.0), -2_147_483_648, "sign-extends");
        assert_eq!(js_to_int32(f64::NAN), 0, "NaN is 0");
        assert_eq!(js_to_int32(-1.9), -1, "truncates");
        assert_eq!(js_fmod(-7.0, 3.0).to_bits(), (-1.0_f64).to_bits(), "dividend's sign");
        assert!(js_fmod(1.0, 0.0).is_nan(), "x % 0 is NaN");
        assert!(js_pow(1.0, f64::INFINITY).is_nan(), "1 ** Infinity is NaN");
        assert_eq!(js_pow(f64::NAN, 0.0).to_bits(), 1.0_f64.to_bits(), "NaN ** 0 is 1");
        assert!(js_pow(2.0, f64::NAN).is_nan(), "x ** NaN is NaN");
        assert_eq!(js_pow(2.0, 10.0).to_bits(), 1024.0_f64.to_bits(), "2 ** 10");
    }

    #[test]
    fn libm_entries_are_the_c_library() {
        let sin_addr: extern "C" fn(f64) -> f64 = sin;
        assert_eq!(sin_addr(0.0).to_bits(), 0.0_f64.to_bits(), "sin(0.0)");
        assert!((cos(0.0) - 1.0).abs() < f64::EPSILON, "cos(0.0)");
        assert_eq!(
            libm_pow(2.0, 1.25).to_bits(),
            2.0_f64.powf(1.25).to_bits(),
            "pow(2.0, 1.25)"
        );
        // A half-integer exponent is correctly rounded (ADR 0160).
        assert_eq!(
            half_pow(4.0, -1.5).to_bits(),
            0.125_f64.to_bits(),
            "4.0 ** -1.5"
        );
    }

    #[test]
    fn unit_ranges_clamp_like_slice_indices() {
        let int = |i: i64| Value::int(i).expect("immediate");
        let none = Value::NONE;
        assert_eq!(list::unit_bounds(none, none, 9), (0, 9), "[:]");
        assert_eq!(list::unit_bounds(int(2), int(5), 9), (2, 3), "[2:5]");
        assert_eq!(list::unit_bounds(int(-3), none, 9), (6, 3), "[-3:]");
        assert_eq!(list::unit_bounds(none, int(-4), 9), (0, 5), "[:-4]");
        assert_eq!(
            list::unit_bounds(int(7), int(100), 9),
            (7, 2),
            "stop past the end"
        );
        assert_eq!(
            list::unit_bounds(int(-100), int(2), 9),
            (0, 2),
            "start before the start"
        );
        assert_eq!(list::unit_bounds(int(6), int(3), 9), (6, 0), "empty");
        assert_eq!(
            list::unit_bounds(int(12), none, 9),
            (9, 0),
            "start past the end"
        );
        assert_eq!(list::unit_bounds(none, none, 0), (0, 0), "empty list");
    }
}
