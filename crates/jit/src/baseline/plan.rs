//! The target-independent half of the baseline tier's backends (docs/adr/0083): the layout
//! constants the templates read, the generic-run analysis and the template plans (attribute
//! hits, arithmetic forms), shared by `arm64.rs` and `x64.rs`.

use core::mem::offset_of;

use abi::{GcHeader, Ins, Kind, Op, Thread, Value};
use objects::Type;
use objects::dict::Dict;
use objects::list::List;
use objects::range::RangeIter;
use objects::seqiter::SeqIter;
use objects::string::Str;
use objects::tuple::Tuple;
use vm::VmThread;
use vm::code::{CallCache, PolyEntry};
use vm::function::Function;
use vm::jit_api::EntrySlot;

use super::{Input, Shared, instruction_len};

/// `Value` bits the templates compare with or store.
pub(super) const NONE: u64 = Value::NONE.to_bits();
pub(super) const TRUE: u64 = Value::TRUE.to_bits();
pub(super) const FALSE: u64 = Value::FALSE.to_bits();
pub(super) const UNBOUND: u64 = Value::UNBOUND.to_bits();
/// `bits >> 47` of every immediate int.
pub(super) const INT_HI: u64 = match Value::int(0) {
    Some(zero) => zero.to_bits() >> 47,
    None => 0,
};
/// `bits >> 47` of the tagged space's base (tag 0).
pub(super) const TAG_BASE: u64 = Value::NAN_BASE >> 47;
/// `bits >> 47` at or above which a value is a heap pointer.
pub(super) const HEAP_HI: u64 = Value::HEAP_MIN >> 47;
/// `bits >> 47` of an exact Python function.
pub(super) const FUNC_HI: u64 = TAG_BASE + Kind::Func as u64;
/// `bits >> 47` of an exact dict.
pub(super) const DICT_HI: u64 = TAG_BASE + Kind::Dict as u64;
/// `bits >> 47` of an exact list.
pub(super) const LIST_HI: u64 = TAG_BASE + Kind::List as u64;
/// `bits >> 47` of an exact tuple.
pub(super) const TUPLE_HI: u64 = TAG_BASE + Kind::Tuple as u64;
/// `bits >> 47` of an exact str.
pub(super) const STR_HI: u64 = TAG_BASE + Kind::Str as u64;
/// `NoSelf`, the method window's empty receiver (F6).
pub(super) const NO_SELF: u64 = Value::NO_SELF.to_bits();
/// `AttrCache::index` of a plan without a `NoDict` shadow check.
pub(super) const NO_DICT_FIELD: u32 = u32::MAX;

/// Field offsets the code reads.
pub(super) const TH_PC: i64 = offset_of!(Thread, pc) as i64;
pub(super) const TH_BASE: i64 = offset_of!(Thread, base) as i64;
pub(super) const TH_POLL: i64 = offset_of!(Thread, poll) as i64;
pub(super) const TH_DEPTH: i64 = offset_of!(Thread, depth) as i64;
pub(super) const TH_STACK_END: i64 = offset_of!(Thread, stack_end) as i64;
pub(super) const TH_HIGH_WATER: i64 = offset_of!(Thread, high_water) as i64;
pub(super) const ALLOWED: i64 = offset_of!(VmThread, baseline_allowed) as i64;
pub(super) const SLOT_PC: i64 = offset_of!(EntrySlot, pc) as i64;
pub(super) const SLOT_MCODE: i64 = offset_of!(EntrySlot, mcode) as i64;
pub(super) const SLOT_RUNNING: i64 = offset_of!(EntrySlot, running) as i64;
pub(super) const SHARED_RUNNING: i64 = offset_of!(Shared, running) as i64;
pub(super) const SHARED_WORD: i64 = offset_of!(Shared, word) as i64;
pub(super) const SITE_CACHED: i64 = offset_of!(CallCache, cached) as i64;
pub(super) const SITE_VERSION: i64 = offset_of!(CallCache, version) as i64;
pub(super) const SITE_AUX: i64 = offset_of!(CallCache, aux) as i64;
pub(super) const SITE_CLASS_VERSION: i64 = offset_of!(CallCache, class_version) as i64;
pub(super) const SITE_INIT: i64 = offset_of!(CallCache, init) as i64;
pub(super) const SHARED_QUICK: i64 = offset_of!(Shared, quick) as i64;
pub(super) const SHARED_ENTRIES: i64 = offset_of!(Shared, entries) as i64;
pub(super) const SHARED_EXITS: i64 = offset_of!(Shared, exits) as i64;
pub(super) const FUNC_KBASE: i64 = Function::KBASE_OFFSET as i64;
pub(super) const FUNC_ENTRY: i64 = Function::ENTRY_OFFSET as i64;
pub(super) const FUNC_ARITY: i64 = Function::FAST_ARITY_OFFSET as i64;
pub(super) const FUNC_GLOBALS: i64 = Function::GLOBALS_OFFSET as i64;
pub(super) const FUNC_BUILTINS: i64 = Function::BUILTINS_OFFSET as i64;
pub(super) const FUNC_CLOSURE: i64 = crate::ir::Field::FuncClosure.offset() as i64;
pub(super) const CELL_CONTENTS: i64 = crate::ir::Field::CellContents.offset() as i64;
pub(super) const STR_HASH: i64 = Str::HASH_OFFSET as i64;
pub(super) const STR_LENGTH: i64 = Str::LENGTH_OFFSET as i64;
pub(super) const STR_STATE: i64 = Str::STATE_OFFSET as i64;
pub(super) const STR_DATA: i64 = Str::DATA_OFFSET as i64;
/// The runtime's shared one-character strings (`Singletons::latin1_chars`), relative to TH
/// (the runtime's first field is its thread).
pub(super) const TH_LATIN1: i64 = (offset_of!(objects::Rt, consts)
    + offset_of!(objects::runtime::Singletons, latin1_chars)) as i64;
pub(super) const TH_LIMIT: i64 = offset_of!(Thread, recursion_limit) as i64;
pub(super) const HDR_TY: i64 = GcHeader::TY_OFFSET as i64;
pub(super) const HDR_GC: i64 = GcHeader::GC_OFFSET as i64;
pub(super) const HDR_AUX: i64 = GcHeader::AUX_OFFSET as i64;
pub(super) const HDR_KIND: i64 = GcHeader::KIND_OFFSET as i64;
/// The first inline value of an `Instance` (right after its header).
pub(super) const INLINE_VALUES: i64 = GcHeader::SIZE as i64;
pub(super) const TYPE_VERSION: i64 = offset_of!(Type, version) as i64;
pub(super) const DICT_KEYS_VERSION: i64 = offset_of!(Dict, keys_version) as i64;
pub(super) const SEQ_SOURCE: i64 = SeqIter::SEQUENCE_OFFSET as i64;
pub(super) const SEQ_INDEX: i64 = SeqIter::INDEX_OFFSET as i64;
pub(super) const LIST_LEN: i64 = List::LEN_OFFSET as i64;
pub(super) const LIST_ITEMS: i64 = List::ITEMS_OFFSET as i64;
pub(super) const RANGE_CURRENT: i64 = RangeIter::CURRENT_OFFSET as i64;
pub(super) const LIST_SORTING: i64 = List::SORTING_OFFSET as i64;
pub(super) const LIST_CAP: i64 = List::CAP_OFFSET as i64;
pub(super) const TUPLE_LEN: i64 = Tuple::LEN_OFFSET as i64;
pub(super) const TUPLE_ITEMS: i64 = Tuple::ITEMS_OFFSET as i64;
pub(super) const RANGE_STEP: i64 = RangeIter::STEP_OFFSET as i64;
pub(super) const RANGE_REMAINING: i64 = RangeIter::REMAINING_OFFSET as i64;
/// Header words relative to `BASE`.
pub(super) const CALLER_BASE: i64 = abi::CALLER_BASE_SLOT as i64 * 8;
pub(super) const RET: i64 = abi::RET_SLOT as i64 * 8;
pub(super) const FUNC: i64 = abi::FUNC_SLOT as i64 * 8;
pub(super) const INFO: i64 = abi::INFO_SLOT as i64 * 8;
/// K-block header words relative to `KBASE`.
pub(super) const K_BASELINE: i64 = vm::code::KBASE_BASELINE_SLOT as i64 * 8;
pub(super) const K_HOT: i64 = -7 * 8;
pub(super) const K_ENTRY_COUNTER: i64 = -8 * 8 + 4;
/// The `FrameInfo` bit of a frame with a frame object (flags bit 15, word bit 31).
pub(super) const INFO_FRAME_OBJECT_BIT: u32 = 16 + 15;

/// The runs of consecutive generic instructions (design §17 "Generic runs"), indexed by
/// instruction word (one entry past the end).
#[derive(Debug, Default)]
pub(super) struct Runs {
    /// The word after the run a generic instruction belongs to (0: not generic).
    pub(super) stop: Vec<usize>,
    /// The canonical quickenable instructions from each generic instruction to its run's
    /// stop (their executions count as inline-cache misses).
    pub(super) quickening: Vec<u32>,
}

impl Runs {
    /// The runs of the generic instructions `generic` (in word order) of `canon`.
    pub(super) fn of(canon: &[Ins], generic: &[(usize, Op)]) -> Option<Self> {
        let mut stop = vec![0; canon.len() + 1];
        let mut quickening = vec![0_u32; canon.len() + 1];
        for &(pc, op) in generic.iter().rev() {
            let end = pc + instruction_len(canon, pc)?;
            let own = u32::from(quickens(op));
            let next = *stop.get(end)?;
            if next == 0 {
                stop[pc] = end;
                quickening[pc] = own;
            } else {
                stop[pc] = next;
                quickening[pc] = quickening[end] + own;
            }
        }
        Some(Self { stop, quickening })
    }

    /// The stop and quickenable count of the run containing word `pc`, if it is generic.
    pub(super) fn at(&self, pc: usize) -> Option<(usize, u32)> {
        match self.stop.get(pc) {
            Some(&stop) if stop != 0 => Some((stop, self.quickening[pc])),
            _ => None,
        }
    }
}

/// The hits of a monomorphic or polymorphic attribute site: `(version, hit)` pairs.
pub(super) fn plans(input: &Input<'_>, op: Op, site: usize) -> Option<Vec<(u32, Hit)>> {
    let record = input.code.attr_sites().get(site)?;
    match op {
        Op::LOAD_ATTR_DICT => versioned(record.type_version)
            .then(|| vec![(record.type_version, Hit::Inline(record.index))]),
        Op::LOAD_ATTR_CLASS if versioned(record.aux_version) => versioned(record.type_version)
            .then(|| {
                let hit = Hit::OfClass(record.cached.to_bits(), record.aux_version);
                vec![(record.type_version, hit)]
            }),
        Op::LOAD_ATTR_CLASS | Op::LOAD_METHOD_FUNC => {
            (versioned(record.type_version) && record.aux_version == 0).then(|| {
                let hit = Hit::constant(record.cached.to_bits(), record.index);
                vec![(record.type_version, hit)]
            })
        }
        Op::LOAD_ATTR_POLY | Op::LOAD_METHOD_POLY => {
            if record.poly.is_null() {
                return None;
            }
            // SAFETY: a polymorphic form's record owns its entries until the code dies.
            let poly = unsafe { &*record.poly };
            let plans: Vec<(u32, Hit)> = poly
                .entries
                .iter()
                .take(poly.len as usize)
                .filter_map(|entry| Some((entry.type_version, Hit::of_entry(entry)?)))
                .collect();
            (!plans.is_empty()).then_some(plans)
        }
        _ => None,
    }
}

/// What an attribute plan does after its type-version guard matched.
#[derive(Clone, Copy, Debug)]
pub(super) enum Hit {
    /// An inline value of an `Instance`, at this index.
    Inline(u32),
    /// A constant (a class attribute or method the version guard proves current).
    Constant(u64),
    /// A constant, when the receiver is an `Instance` whose `__dict__` field (this index)
    /// is unset, so no instance attribute can shadow it.
    Unshadowed(u64, u32),
    /// A constant of a class receiver (a type whose own version is this one).
    OfClass(u64, u32),
}

impl Hit {
    /// The hit of a polymorphic entry, or `None` for a plan this backend leaves to the
    /// generic step (fields, materialised dicts, shadow checks).
    pub(super) fn of_entry(entry: &PolyEntry) -> Option<Self> {
        if !versioned(entry.type_version) {
            return None;
        }
        if entry.form == Op::LOAD_ATTR_DICT as u8 {
            Some(Self::Inline(entry.index))
        } else if entry.form == Op::LOAD_ATTR_CLASS as u8
            || entry.form == Op::LOAD_METHOD_FUNC as u8
        {
            Some(Self::constant(entry.cached.to_bits(), entry.index))
        } else {
            None
        }
    }

    /// The hit of a class-value plan whose shadow check is `index` ([`NO_DICT_FIELD`]: none).
    pub(super) const fn constant(bits: u64, index: u32) -> Self {
        if index == NO_DICT_FIELD {
            Self::Constant(bits)
        } else {
            Self::Unshadowed(bits, index)
        }
    }
}

/// Whether `op` is a canonical form that quickening specialises (its sites count toward
/// recompilation while they run as generic steps).
pub(super) fn quickens(op: Op) -> bool {
    op == op.canonical()
        && matches!(
            op,
            Op::LOAD_ATTR
                | Op::STORE_ATTR
                | Op::LOAD_METHOD
                | Op::LOAD_GLOBAL
                | Op::CALL
                | Op::CALL_METHOD
                | Op::GET_ITEM
                | Op::SET_ITEM
                | Op::ITER_NEXT
        )
}

/// Whether a recorded version can match a live one (0 and the `--deopt-stress` poison never
/// do).
pub(super) const fn versioned(version: u32) -> bool {
    version != 0 && version != vm::quicken::POISON
}

/// A binary operation with a template.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Arith {
    Add,
    Sub,
    Mul,
    TrueDiv,
    And,
    Or,
    Xor,
    Mod,
    FloorDiv,
    Lshift,
    Rshift,
}

/// The operand shape of a binary opcode (in-place forms are `Vv`/`Vk`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Form {
    /// `R[B] op R[C]`.
    Vv,
    /// `R[B] op K[C]`.
    Vk,
    /// `K[C] op R[B]`.
    Kv,
}

impl Arith {
    /// Whether the template handles ints only (others mix ints and floats).
    pub(super) const fn int_only(self) -> bool {
        !matches!(self, Self::Add | Self::Sub | Self::Mul | Self::TrueDiv)
    }

    /// The operation and shape of `op`, when it has a template.
    pub(super) const fn of(op: Op) -> Option<(Self, Form)> {
        Some(match op {
            Op::ADDVV | Op::IADDVV => (Self::Add, Form::Vv),
            Op::SUBVV | Op::ISUBVV => (Self::Sub, Form::Vv),
            Op::MULVV | Op::IMULVV => (Self::Mul, Form::Vv),
            Op::TRUEDIVVV | Op::ITRUEDIVVV => (Self::TrueDiv, Form::Vv),
            Op::ADDVK | Op::IADDVK => (Self::Add, Form::Vk),
            Op::SUBVK | Op::ISUBVK => (Self::Sub, Form::Vk),
            Op::MULVK | Op::IMULVK => (Self::Mul, Form::Vk),
            Op::TRUEDIVVK | Op::ITRUEDIVVK => (Self::TrueDiv, Form::Vk),
            Op::ADDKV => (Self::Add, Form::Kv),
            Op::SUBKV => (Self::Sub, Form::Kv),
            Op::MULKV => (Self::Mul, Form::Kv),
            Op::TRUEDIVKV => (Self::TrueDiv, Form::Kv),
            Op::ANDVV | Op::IANDVV => (Self::And, Form::Vv),
            Op::ORVV | Op::IORVV => (Self::Or, Form::Vv),
            Op::XORVV | Op::IXORVV => (Self::Xor, Form::Vv),
            Op::ANDVK | Op::IANDVK => (Self::And, Form::Vk),
            Op::ORVK | Op::IORVK => (Self::Or, Form::Vk),
            Op::XORVK | Op::IXORVK => (Self::Xor, Form::Vk),
            Op::ANDKV => (Self::And, Form::Kv),
            Op::ORKV => (Self::Or, Form::Kv),
            Op::XORKV => (Self::Xor, Form::Kv),
            Op::MODVV | Op::IMODVV => (Self::Mod, Form::Vv),
            Op::MODVK | Op::IMODVK => (Self::Mod, Form::Vk),
            Op::MODKV => (Self::Mod, Form::Kv),
            Op::FLOORDIVVV | Op::IFLOORDIVVV => (Self::FloorDiv, Form::Vv),
            Op::FLOORDIVVK | Op::IFLOORDIVVK => (Self::FloorDiv, Form::Vk),
            Op::FLOORDIVKV => (Self::FloorDiv, Form::Kv),
            Op::LSHIFTVV | Op::ILSHIFTVV => (Self::Lshift, Form::Vv),
            Op::LSHIFTVK | Op::ILSHIFTVK => (Self::Lshift, Form::Vk),
            Op::LSHIFTKV => (Self::Lshift, Form::Kv),
            Op::RSHIFTVV | Op::IRSHIFTVV => (Self::Rshift, Form::Vv),
            Op::RSHIFTVK | Op::IRSHIFTVK => (Self::Rshift, Form::Vk),
            Op::RSHIFTKV => (Self::Rshift, Form::Kv),
            _ => return None,
        })
    }
}

/// A register or constant operand.
#[derive(Clone, Copy, Debug)]
pub(super) enum Operand {
    /// `R[index]`.
    R(usize),
    /// `K[index]`.
    K(usize),
}


/// Whether the `CALL_PY_EXACT`/`CALL_METHOD_PY_EXACT` site at word `pc` caches a function
/// without a fast frame push (a generator or coroutine function, defaults to fill): the
/// call templates would take their slow path on every call, so the site stays generic.
pub(super) fn frameless_py_site(input: &Input<'_>, pc: usize) -> bool {
    let Some(word) = input.canon.get(pc + 1) else {
        return false;
    };
    let Some(site) = input.code.call_sites().get(word.bits() as usize) else {
        return false;
    };
    let cached = site.cached;
    if cached.to_bits() >> 47 != FUNC_HI {
        return false;
    }
    // SAFETY: an exact function value (its tag checked), kept alive by the site's plan.
    let function = unsafe { vm::function::frame_function(cached) };
    function.fast_arity() == vm::function::NO_FAST_ARITY
}
