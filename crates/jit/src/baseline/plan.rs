//! The target-independent half of the baseline tier's backends (docs/adr/0083): the layout
//! constants the templates read, the generic-run analysis and the template plans (attribute
//! hits, arithmetic forms), shared by `arm64.rs` and `x64.rs`.

use core::mem::offset_of;

use abi::{CmpFlags, CmpOp, GcHeader, Ins, Kind, ObjKind, Op, Thread, Value};
use objects::{Gc, Type};
use objects::dict::Dict;
use objects::list::{self, LIST_WORDS, List};
use objects::range::RangeIter;
use objects::seqiter::SeqIter;
use objects::string::Str;
use objects::tuple::Tuple;
use vm::VmThread;
use vm::code::{CallCache, Code, PolyEntry};
use vm::function::Function;
use vm::generator::{GenCore, GenState};
use vm::jit_api::EntrySlot;
use vm::jit_api::js_cache::PrototypeMethod;

use super::{Input, NewPlan, Shared, instruction_len, js};

/// `Value` bits the templates compare with or store.
pub(super) const NONE: u64 = Value::NONE.to_bits();
pub(super) const TRUE: u64 = Value::TRUE.to_bits();
pub(super) const FALSE: u64 = Value::FALSE.to_bits();
pub(super) const UNBOUND: u64 = Value::UNBOUND.to_bits();
pub(super) const UNDEFINED: u64 = Value::UNDEFINED.to_bits();
/// `bits >> 47` of every immediate int.
pub(super) const INT_HI: u64 = match Value::int(0) {
    Some(zero) => zero.to_bits() >> 47,
    None => 0,
};
/// `bits >> 47` of every bool.
pub(super) const BOOL_HI: u64 = FALSE >> 47;
/// `bits >> 47` of the tagged space's base (tag 0).
pub(super) const TAG_BASE: u64 = Value::NAN_BASE >> 47;
/// `bits >> 47` at or above which a value is a heap pointer, and that of a heap object
/// without a dedicated kind (`Kind::Obj`: instances, classes).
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
/// `bits >> 47` of an exact integer outside the immediate range.
pub(super) const BIGINT_HI: u64 = TAG_BASE + Kind::BigInt as u64;
/// `NoSelf`, the method window's empty receiver (F6).
pub(super) const NO_SELF: u64 = Value::NO_SELF.to_bits();
/// `AttrCache::aux_version` of a `LOAD_METHOD_FUNC` plan for a class receiver whose cached
/// value is a builtin `classmethod_descriptor` (the interpreter's `ON_CLASS |
/// CLASS_DESCRIPTOR`): `index` holds the class's version, and the call takes the class (the
/// receiver) first.
const CLASS_DESCRIPTOR_ON_CLASS: u32 = (1 << 31) | 3;

/// Field offsets the code reads.
pub(super) const TH_PC: i64 = offset_of!(Thread, pc) as i64;
pub(super) const TH_EXC: i64 = offset_of!(Thread, exc) as i64;
/// The definition word of a native function (ADR 0184 typed calls compare it).
pub(super) const NATIVE_DEF: i64 = objects::descr::NativeFunction::DEF_OFFSET as i64;
pub(super) const TH_BASE: i64 = offset_of!(Thread, base) as i64;
pub(super) const TH_POLL: i64 = offset_of!(Thread, poll) as i64;
pub(super) const TH_DEPTH: i64 = offset_of!(Thread, depth) as i64;
pub(super) const TH_STACK_END: i64 = offset_of!(Thread, stack_end) as i64;
pub(super) const TH_HIGH_WATER: i64 = offset_of!(Thread, high_water) as i64;
pub(super) const ALLOWED: i64 = VmThread::BASELINE_ALLOWED_OFFSET as i64;
pub(super) const TH_INTERP: i64 = Thread::INTERP_OFFSET as i64;
pub(super) const SLOT_PC: i64 = offset_of!(EntrySlot, pc) as i64;
pub(super) const SLOT_MCODE: i64 = offset_of!(EntrySlot, mcode) as i64;
pub(super) const SLOT_RUNNING: i64 = offset_of!(EntrySlot, running) as i64;
pub(super) const SHARED_RUNNING: i64 = offset_of!(Shared, running) as i64;
pub(super) const TH_WORD: i64 =
    (VmThread::JIT_LOCAL_OFFSET + vm::jit_api::JitLocal::BASELINE_WORD_OFFSET) as i64;
pub(super) const SITE_CACHED: i64 = offset_of!(CallCache, cached) as i64;
pub(super) const SITE_VERSION: i64 = offset_of!(CallCache, version) as i64;
pub(super) const SITE_AUX: i64 = offset_of!(CallCache, aux) as i64;
pub(super) const SITE_CLASS_VERSION: i64 = offset_of!(CallCache, class_version) as i64;
pub(super) const SITE_INIT: i64 = offset_of!(CallCache, init) as i64;
/// The `Math` leaf id byte of a `NO_SELF` call site, which a compiled `Math` leaf guards.
pub(super) const SITE_MATH_LEAF: i64 = vm::jit_api::MATH_LEAF_OFFSET as i64;
/// The `Value` bits of `NaN` as a leaf answers it (`charCodeAt` out of range, `Math.max`
/// of a NaN).
pub(super) const NAN: u64 = Value::from_f64(f64::NAN).to_bits();
/// The list header flags a compiled `push` (locked) or `pop` (locked or holey) declines on.
pub(super) const LIST_JS_LOCKED: u32 = objects::list::JS_LOCKED;
pub(super) const LIST_JS_HOLES: u32 = objects::list::JS_HOLES;
/// The `Str` state bits of a width above one byte (bits 0-2 hold 0 or 1 for one-byte text).
pub(super) const STR_WIDE: u32 = 6;
pub(super) const SHARED_QUICK: i64 = offset_of!(Shared, quick) as i64;
pub(super) const SHARED_ENTRIES: i64 = offset_of!(Shared, entries) as i64;
pub(super) const SHARED_EXITS: i64 = offset_of!(Shared, exits) as i64;
pub(super) const SHARED_JS_IN: i64 = offset_of!(Shared, js_in_words) as i64;
pub(super) const SHARED_CARD_CACHE: i64 = offset_of!(Shared, card_cache) as i64;
/// `KBASE` of a function: its code's once linked, else the unlinked header's.
pub(super) const FUNC_KBASE: i64 = Function::KBASE_OFFSET as i64;
/// The entry word in the K block header, from a function's `KBASE`.
pub(super) const K_ENTRY: i64 = vm::code::Code::K_ENTRY_OFFSET as i64;
pub(super) const FUNC_VERSION: i64 = Function::VERSION_OFFSET as i64;
/// The exact arities in the K block header, from a function's `KBASE` (none in the
/// unlinked header: the compare with a call's count is what keeps unlinked functions off
/// the exact paths).
pub(super) const K_ARITY: i64 = vm::code::Code::K_FAST_ARITY_OFFSET as i64;
pub(super) const K_RECEIVER_ARITY: i64 = vm::code::Code::K_RECEIVER_ARITY_OFFSET as i64;
pub(super) const FUNC_CODE: i64 = Function::CODE_OFFSET as i64;
pub(super) const CODE_FRAMESIZE: i64 = vm::code::Code::FRAMESIZE_OFFSET as i64;
pub(super) const FUNC_GLOBALS: i64 = Function::GLOBALS_OFFSET as i64;
pub(super) const FUNC_BUILTINS: i64 = Function::BUILTINS_OFFSET as i64;
pub(super) const FUNC_CLOSURE: i64 = crate::ir::Field::FuncClosure.offset() as i64;
pub(super) const CELL_CONTENTS: i64 = crate::ir::Field::CellContents.offset() as i64;
pub(super) const DICT_USED: i64 = Dict::USED_OFFSET as i64;
pub(super) const STR_HASH: i64 = Str::HASH_OFFSET as i64;
pub(super) const STR_LENGTH: i64 = Str::LENGTH_OFFSET as i64;
pub(super) const STR_STATE: i64 = Str::STATE_OFFSET as i64;
pub(super) const STR_DATA: i64 = Str::DATA_OFFSET as i64;
/// A string's UTF-16 layout word: zero when its UTF-16 length is its code-point count.
pub(super) const STR_UTF16_BACK: i64 = Str::UTF16_BACK_OFFSET as i64;
/// The runtime's shared one-character strings, relative to the interpreter.
pub(super) const INTERP_LATIN1: i64 = objects::runtime::RtShared::LATIN1_OFFSET as i64;
pub(super) const INTERP_JS_NEW: i64 =
    vm::state::Interpreter::intrinsic_offset(compiler::Intrinsic::JsNew) as i64;
pub(super) const TH_LIMIT: i64 = offset_of!(Thread, recursion_limit) as i64;
pub(super) const HDR_TY: i64 = GcHeader::TY_OFFSET as i64;
pub(super) const HDR_GC: i64 = GcHeader::GC_OFFSET as i64;
pub(super) const HDR_AUX: i64 = GcHeader::AUX_OFFSET as i64;
pub(super) const HDR_KIND: i64 = GcHeader::KIND_OFFSET as i64;
/// The first inline value of an `Instance` (right after its header).
pub(super) const INLINE_VALUES: i64 = GcHeader::SIZE as i64;
pub(super) const TYPE_VERSION: i64 = offset_of!(Type, version) as i64;
pub(super) const DICT_KEYS_VERSION: i64 = offset_of!(Dict, keys_version) as i64;
/// A JS method site's holder-slot word: nonzero while `aux_version` is a keys version
/// rather than a dict guard (caches.md, "JS site fields").
pub(super) const ATTR_TYPE_ADDR: i64 = offset_of!(vm::code::AttrCache, type_addr) as i64;
/// The byte of a native method's definition that says whether it takes the JS receiver.
pub(super) const DEF_JS_RECEIVER: i64 = offset_of!(objects::MethodDef, js_receiver) as i64;
pub(super) const DICT_SHAPE: i64 = Dict::SHAPE_OFFSET as i64;
pub(super) const DICT_VALUES: i64 = Dict::INLINE_VALUES_OFFSET as i64;
pub(super) const EXTERNAL_VALUES: u32 = objects::dict::DictShape::EXTERNAL_VALUES as u32;
pub(super) const STRING_SHAPE_MASK: u32 = !objects::dict::DictShape::SYMBOL_SUFFIX as u32;
pub(super) const JS_SLOT_IC: i64 = offset_of!(js::Site, interpreter) as i64;
pub(super) const ATTR_NAME: i64 = offset_of!(vm::code::AttrCache, name) as i64;
pub(super) const ATTR_COUNTER: i64 = (offset_of!(vm::code::AttrCache, state) + offset_of!(vm::code::SiteState, counter)) as i64;
pub(super) const ATTR_GUARD: i64 = offset_of!(vm::code::AttrCache, aux_version) as i64;
pub(super) const ATTR_INDEX: i64 = offset_of!(vm::code::AttrCache, index) as i64;
/// A certified materialized string/symbol table; never an inline slot shape (caches.md).
pub(super) const JS_PLAIN_TABLE: u32 = objects::dict::DictShape::SYMBOL_SUFFIX as u32;
pub(super) const TABLE_BASE: i64 = Dict::LITERAL_OWNER_OFFSET as i64;
pub(super) const TABLE_ENTRIES_LEN: i64 = Dict::ENTRIES_LEN_OFFSET as i64 - TABLE_BASE;
pub(super) const TABLE_ENTRIES: i64 = Dict::ENTRIES_OFFSET as i64 - TABLE_BASE;
pub(super) const JS_SLOT_SHAPE: i64 = offset_of!(js::Site, shape) as i64;
pub(super) const JS_SLOT_INDEX: i64 = offset_of!(js::Site, index) as i64;
pub(super) const JS_SLOT_ENTRY: i64 = offset_of!(js::Site, entry) as i64;
pub(super) const JS_SLOT_VERSION: i64 = offset_of!(js::Site, version) as i64;
pub(super) const JS_SLOT_PTR: i64 = offset_of!(js::Site, ptr) as i64;
pub(super) const DICT_SLOTS: i64 = Dict::SLOTS_OFFSET as i64;
pub(super) const DICT_INDICES: i64 = Dict::INDICES_OFFSET as i64;
pub(super) const DICT_ENTRIES: i64 = Dict::ENTRIES_OFFSET as i64;
pub(super) const DICT_MODE: i64 = Dict::MODE_OFFSET as i64;
/// The largest slot count whose index table has one-byte entries (`dict::index::width`).
pub(super) const DICT_BYTE_SLOTS: u64 = 256;
/// The one-byte index table's `DUMMY` (254) and `EMPTY` (255) entries start here.
pub(super) const DICT_BYTE_SENTINEL: u32 = 254;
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
/// `KBASE` offset of the loop-slot mask of the hot counters (`KBlockHeader::hot_mask`).
pub(super) const K_HOT_MASK: i64 = -8 * 8;
/// [`GenCore`] field offsets.
pub(super) const GEN_STATE: i64 = GenCore::STATE_OFFSET as i64;
pub(super) const GEN_FLAGS: i64 = GenCore::FLAGS_OFFSET as i64;
pub(super) const GEN_PC: i64 = GenCore::PC_OFFSET as i64;
pub(super) const GEN_YIELD_PC: i64 = GenCore::YIELD_PC_OFFSET as i64;
pub(super) const GEN_SEND_SLOT: i64 = GenCore::SEND_SLOT_OFFSET as i64;
pub(super) const GEN_NSLOTS: i64 = GenCore::NSLOTS_OFFSET as i64;
pub(super) const GEN_IMAGE_TOP: i64 = GenCore::IMAGE_TOP_OFFSET as i64;
pub(super) const GEN_FUNC: i64 = GenCore::FUNC_OFFSET as i64;
pub(super) const GEN_FRAME: i64 = GenCore::FRAME_OFFSET as i64;
pub(super) const GEN_IMAGE: i64 = GenCore::IMAGE_OFFSET as i64;
pub(super) const GEN_EXC: i64 = GenCore::EXC_OFFSET as i64;
/// `ExcEntry::previous`.
pub(super) const EXC_PREVIOUS: i64 = vm::state::ExcEntry::PREVIOUS_OFFSET as i64;
/// `ExcEntry::value`.
pub(super) const EXC_VALUE: i64 = vm::state::ExcEntry::VALUE_OFFSET as i64;
/// `ExcEntry::owner`.
pub(super) const EXC_OWNER: i64 = vm::state::ExcEntry::OWNER_OFFSET as i64;
/// The handled-exception stack's top, relative to TH.
pub(super) const TH_EXC_TOP: i64 = VmThread::EXC_TOP_OFFSET as i64;
/// `GenState` bytes.
pub(super) const GEN_SUSPENDED: u8 = GenState::Suspended as u8;
pub(super) const GEN_RUNNING: u8 = GenState::Running as u8;
pub(super) const GEN_FINISHED: u8 = GenState::Finished as u8;
/// The `FrameRet` kind bits of a `GEN` frame's return word.
pub(super) const RET_GEN: i32 = abi::FrameKind::Gen as i32;
/// The `GcHeader` gc-byte bit of an object whose stores need the write barrier (`WATCH`).
pub(super) const GC_WATCH: i32 = 1;

/// The `FrameInfo` bit of a frame with a frame object (flags bit 15, word bit 31).
pub(super) const INFO_FRAME_OBJECT_BIT: u32 = 16 + 15;

/// The runs of consecutive generic instructions (design §17 "Generic runs"), indexed by
/// instruction word (one entry past the end).
#[derive(Clone, Debug, Default)]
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
        // The other class-receiver method plans stage `NO_SELF` or a wrapper's callable: the
        // generic step.
        Op::LOAD_METHOD_FUNC if record.aux_version == CLASS_DESCRIPTOR_ON_CLASS => {
            (versioned(record.type_version) && versioned(record.index)).then(|| {
                let hit = Hit::OfClass(record.cached.to_bits(), record.index);
                vec![(record.type_version, hit)]
            })
        }
        Op::LOAD_ATTR_CLASS | Op::LOAD_METHOD_FUNC => {
            (versioned(record.type_version) && record.aux_version == 0)
                .then(|| Hit::constant(record.cached.to_bits(), record.index))
                .flatten()
                .map(|hit| vec![(record.type_version, hit)])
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
    /// A constant, when the receiver is an `Instance` or a builtin subclass instance in a
    /// representation of `objects::instance::KNOWN_FIELDS` whose `__dict__` field (this
    /// index) is unset, so no instance attribute can shadow it.
    Unshadowed(u64, u32),
    /// A constant of a class receiver (a type whose own version is this one).
    OfClass(u64, u32),
}

impl Hit {
    /// The hit of a polymorphic entry, or `None` for a plan this backend leaves to the
    /// generic step (fields, materialised dicts, shadow checks).
    pub(super) const fn of_entry(entry: &PolyEntry) -> Option<Self> {
        if !versioned(entry.type_version) {
            return None;
        }
        if entry.form == Op::LOAD_ATTR_DICT as u8 {
            Some(Self::Inline(entry.index))
        } else if entry.form == Op::LOAD_ATTR_CLASS as u8
            || entry.form == Op::LOAD_METHOD_FUNC as u8
        {
            Self::constant(entry.cached.to_bits(), entry.index)
        } else {
            None
        }
    }

    /// The hit of a class-value plan whose shadow check is `index`.
    pub(super) const fn constant(bits: u64, index: u32) -> Option<Self> {
        match objects::attrs::ShadowCheck::decode(index) {
            objects::attrs::ShadowCheck::None => Some(Self::Constant(bits)),
            objects::attrs::ShadowCheck::NoDict { field } => Some(Self::Unshadowed(bits, field)),
            objects::attrs::ShadowCheck::NoDictAndUnset { .. } => None,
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
                | Op::JS_GET_ELEM
                | Op::JS_SET_ELEM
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

/// A JS ordering or equality relation on numbers, which is also valid for strict equality.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum JsCmp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

impl JsCmp {
    /// Returns the operands, comparison, whether it is strict equality, and branch sense.
    pub(super) const fn branch(ins: Ins) -> Option<((Operand, Operand), Self, bool, bool)> {
        use compiler::opflags as f;
        let flags = ins.c() as u32;
        let id = (flags & f::JS_BR_CMP_MAX) >> 1;
        let cmp = match id {
            f::JS_BR_CMP_SEQ | f::JS_BR_CMP_AEQ => Self::Eq,
            f::JS_BR_CMP_SNE | f::JS_BR_CMP_ANE => Self::Ne,
            f::JS_BR_CMP_LT => Self::Lt,
            f::JS_BR_CMP_LE => Self::Le,
            f::JS_BR_CMP_GT => Self::Gt,
            f::JS_BR_CMP_GE => Self::Ge,
            _ => return None,
        };
        let a = Operand::R(ins.a());
        let operands = if flags & f::JS_BR_CMP_CONST == 0 {
            (a, Operand::R(ins.b()))
        } else if flags & f::JS_BR_CMP_CONST_LEFT == 0 {
            (a, Operand::K(ins.b()))
        } else {
            (Operand::K(ins.b()), a)
        };
        let strict = matches!(id, f::JS_BR_CMP_SEQ | f::JS_BR_CMP_SNE);
        Some((operands, cmp, strict, flags & f::JS_BR_CMP_SENSE_BIT != 0))
    }

    /// The relation with its operands exchanged (`k < v` is `v > k`), for templates that
    /// keep a constant operand out of a register.
    pub(super) const fn swapped(self) -> Self {
        match self {
            Self::Lt => Self::Gt,
            Self::Le => Self::Ge,
            Self::Gt => Self::Lt,
            Self::Ge => Self::Le,
            other => other,
        }
    }
}

/// A numeric constant operand of a JS template, whose type checks and unboxing the template
/// does at compile time.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum NumK {
    /// An immediate int (47-bit payload).
    Int(i64),
    /// A float.
    Double(f64),
}

impl NumK {
    /// The numeric constant `value`, `None` for every other value.
    pub(super) const fn of(value: Value) -> Option<Self> {
        if value.is_int() {
            Some(Self::Int(value.as_int()))
        } else if value.is_float() {
            Some(Self::Double(value.as_f64()))
        } else {
            None
        }
    }

    /// The bits of the constant converted to a double (exact: a payload has 47 bits).
    pub(super) const fn double_bits(self) -> u64 {
        match self {
            #[expect(clippy::cast_precision_loss, reason = "47-bit payloads convert exactly")]
            Self::Int(int) => (int as f64).to_bits(),
            Self::Double(double) => double.to_bits(),
        }
    }
}

/// A `JS_BINOP` or `JS_BINOP_K` operator with a numeric or strict-equality template.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum JsArith {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    /// The 32-bit operators on immediate ints (`ToInt32` is the low 32 bits).
    And,
    Or,
    Xor,
    Shl,
    Shr,
    Ushr,
    /// Comparison and whether it is strict equality, without coercion.
    Cmp(JsCmp, bool),
}

impl JsArith {
    /// `JS_BINOP` or `JS_BINOP_K` template, with constant operands in evaluation order.
    pub(super) const fn of(ins: Ins, x: u32) -> Option<(Self, (Operand, Operand))> {
        use compiler::opflags as f;
        let b = Operand::R(ins.b());
        let operands = if ins.op_byte() == Op::JS_BINOP_K as u8 {
            if x & f::JS_BINOP_K_LEFT == 0 {
                (b, Operand::K(ins.c()))
            } else {
                (Operand::K(ins.c()), b)
            }
        } else {
            (b, Operand::R(ins.c()))
        };
        let op = match x & !f::JS_BINOP_K_LEFT {
            f::JS_OP_ADD => Self::Add,
            f::JS_OP_SUB => Self::Sub,
            f::JS_OP_MUL => Self::Mul,
            f::JS_OP_DIV => Self::Div,
            f::JS_OP_MOD => Self::Mod,
            f::JS_OP_BITAND => Self::And,
            f::JS_OP_BITOR => Self::Or,
            f::JS_OP_BITXOR => Self::Xor,
            f::JS_OP_SHL => Self::Shl,
            f::JS_OP_SHR => Self::Shr,
            f::JS_OP_USHR => Self::Ushr,
            f::JS_OP_SEQ => Self::Cmp(JsCmp::Eq, true),
            f::JS_OP_SNE => Self::Cmp(JsCmp::Ne, true),
            f::JS_OP_AEQ => Self::Cmp(JsCmp::Eq, false),
            f::JS_OP_ANE => Self::Cmp(JsCmp::Ne, false),
            f::JS_OP_LT => Self::Cmp(JsCmp::Lt, false),
            f::JS_OP_LE => Self::Cmp(JsCmp::Le, false),
            f::JS_OP_GT => Self::Cmp(JsCmp::Gt, false),
            f::JS_OP_GE => Self::Cmp(JsCmp::Ge, false),
            _ => return None,
        };
        Some((op, operands))
    }
}

/// Only the sampled fast way is emitted at a warmed site. Other ways and untrained
/// sites use the cache stub; no guest-visible action is performed by a failed guard.
/// `Prototype` is a native method of `Array.prototype` or `String.prototype` that a method
/// load's site mirrors (`vm::jit_api::js_cache::prototype_method_hint`). `Length` is an
/// exact Array's (`true`) or a BMP string's (`false`) `.length` (`length_hint`). `StringIndex`
/// is a one-byte string's shared one-character string at an immediate index; `Literal(hint)`
/// the own entry of an exact dict with a literal's keys found by identity, entry `hint` first.
#[derive(Clone, Copy)]
pub(super) enum InlineJs {
    Shape(u16, u32),
    Dense,
    TypedNumber(vm::jit_api::js_cache::TypedIndex),
    Table,
    Prototype(PrototypeMethod),
    Length(bool),
    StringIndex,
    Literal(u32),
    /// A typed array's (exact or subclass instance) method or `length`/`byteLength`/
    /// `byteOffset` the site's single `Plan::TypedMember` way pins.
    TypedMember(vm::jit_api::js_cache::TypedMemberHint),
    /// An instance of a JS class extending `Array` without own property storage: the
    /// member of its class views or of `Array.prototype` the site's single
    /// `Plan::ArrayMember` way pins.
    ArrayMember(vm::jit_api::js_cache::ArrayMemberHint),
}

impl InlineJs {
    pub(super) fn of(input: &Input<'_>, pc: usize, ins: Ins, op: Op) -> Option<Self> {
        use vm::jit_api::js_cache::{dense_array_hint, length_hint, prototype_method_hint, string_slot_hint};
        match op {
            Op::JS_GET_PROP | Op::JS_SET_PROP | Op::JS_LOAD_METHOD => {
                let site = input.code.attr_sites().get(ins.c())?;
                if op == Op::JS_LOAD_METHOD && let Some(method) = prototype_method_hint(site) {
                    return Some(Self::Prototype(method));
                }
                if op == Op::JS_GET_PROP && let Some(array) = length_hint(site) {
                    return Some(Self::Length(array));
                }
                if op != Op::JS_SET_PROP
                    && let Some(member) = vm::jit_api::js_cache::typed_member_hint(site)
                    && member.function.is_none() == (op == Op::JS_GET_PROP)
                    && member.dict_field.is_none_or(|field| field <= 4000)
                {
                    return Some(Self::TypedMember(member));
                }
                if op != Op::JS_SET_PROP && let Some(member) = vm::jit_api::js_cache::array_member_hint(site) {
                    return Some(Self::ArrayMember(member));
                }
                // A method site's guard is a dict's only without a holder slot.
                if (op == Op::JS_GET_PROP || (op == Op::JS_LOAD_METHOD && site.type_addr == 0))
                    && site.aux_version == JS_PLAIN_TABLE
                    && site.state.counter == vm::quicken::SPECIALISED { return Some(Self::Table); }
                let (shape, index) = string_slot_hint(site)?;
                Some(Self::Shape(shape, index))
            }
            Op::JS_GET_ELEM | Op::JS_SET_ELEM => {
                use vm::jit_api::js_cache::{literal_elem_hint, string_index_hint};
                let site = input.code.item_sites().get(input.canon[pc+1].bits() as usize)?;
                if dense_array_hint(site) {
                    return Some(Self::Dense);
                }
                use vm::js_runtime::buffers::ElemKind::{F32, F64, I8, I16, I32, U8, U16, U32};
                if let Some(hint) = vm::jit_api::js_cache::typed_index_hint(site)
                    && matches!(hint.kind, I8 | U8 | I16 | U16 | I32 | U32 | F32 | F64)
                {
                    return Some(Self::TypedNumber(hint));
                }
                if op == Op::JS_GET_ELEM && string_index_hint(site) {
                    return Some(Self::StringIndex);
                }
                literal_elem_hint(site).map(Self::Literal)
            }
            _ => None,
        }
    }
}

/// The operands (key, object) of a `JS_BINOP` or `JS_BINOP_K` `in`, in evaluation order.
pub(super) const fn js_in_operands(ins: Ins, x: u32) -> Option<(Operand, Operand)> {
    use compiler::opflags as f;
    if x & !f::JS_BINOP_K_LEFT != f::JS_OP_IN {
        return None;
    }
    let b = Operand::R(ins.b());
    Some(if ins.op_byte() == Op::JS_BINOP_K as u8 {
        if x & f::JS_BINOP_K_LEFT == 0 { (b, Operand::K(ins.c())) } else { (Operand::K(ins.c()), b) }
    } else {
        (b, Operand::R(ins.c()))
    })
}

/// A JS property that can use the instance version/inline-slot templates.
pub(super) fn js_instance_hit(input: &Input<'_>, ins: Ins, op: Op) -> Option<(u32, Hit)> {
    use objects::attrs::{LoadPlan, ShadowCheck};
    if input.deopt || !matches!(op, Op::JS_GET_PROP | Op::JS_SET_PROP | Op::JS_LOAD_METHOD) {
        return None;
    }
    let site = input.code.attr_sites().get(ins.c())?;
    match vm::jit_api::js_cache::instance_hint(site)? {
        LoadPlan::InlineValue { type_version, index }
            if versioned(type_version) && op != Op::JS_LOAD_METHOD && index <= 4095 =>
            Some((type_version, Hit::Inline(index))),
        LoadPlan::Method { type_version, function, shadow }
            if versioned(type_version) && op == Op::JS_LOAD_METHOD => {
                let hit = match shadow {
                    ShadowCheck::None => Hit::Constant(function.to_bits()),
                    ShadowCheck::NoDict { field } if field == u32::from(objects::instance::INLINE_DICT_FIELD) || field <= 4000 =>
                        Hit::Unshadowed(function.to_bits(), field),
                    _ => return None,
                };
                Some((type_version, hit))
            }
        _ => None,
    }
}

/// The leaf and live cache record for a property or item instruction.
pub(super) struct AccessPlan {
    pub(super) helper: *const (),
    pub(super) site: usize,
    pub(super) arg: Option<AccessArg>,
    pub(super) value: Option<usize>,
    pub(super) dest: Option<usize>,
}

pub(super) enum AccessArg {
    Slot(usize),
    Address(usize),
}

impl AccessPlan {
    pub(super) fn of(input: &Input<'_>, pc: usize, ins: Ins, op: Op) -> Option<Self> {
        use AccessArg::{Address, Slot};
        // Let the interpreter poison its own caches in deopt stress mode.
        if input.deopt {
            return None;
        }
        let site = if matches!(
            op,
            Op::GET_ITEM_K | Op::SET_ITEM_K | Op::JS_GET_ELEM | Op::JS_SET_ELEM
        ) {
            let index = input.canon[pc + 1].bits() as usize;
            let site = input.code.item_sites().get(index)?;
            // A cold computed-key site has no layout to inline. Let its generic run
            // train and count toward recompilation, as for GET_ITEM/SET_ITEM. Calling
            // the cache stub here would keep even a subsequently monomorphic site out
            // of native code: successful helper calls never count as template misses.
            if matches!(op, Op::JS_GET_ELEM | Op::JS_SET_ELEM)
                && input.exec_op(pc) == Some(op)
                && site.state.counter != vm::quicken::DISABLED
            {
                return None;
            }
            core::ptr::from_ref(site).addr()
        } else {
            if input.js_sites.is_null() || ins.c() >= input.code.attr_sites().len() {
                return None;
            }
            input.js_sites.wrapping_add(ins.c()).addr()
        };
        let (helper, arg, value, dest) = match op {
            Op::GET_ITEM_K => (super::dict_slot_get as *const (), None, None, Some(ins.a())),
            Op::SET_ITEM_K => (super::dict_slot_set as *const (), Some(Slot(ins.a())), None, None),
            Op::JS_GET_PROP => (js::Slot::GetProp.helper(), None, None, Some(ins.a())),
            Op::JS_SET_PROP => (js::set_prop as *const (), Some(Slot(ins.a())), None, None),
            Op::JS_LOAD_METHOD => (
                js::load_method as *const (),
                Some(Address(ins.a() + 2)),
                None,
                Some(ins.a()),
            ),
            Op::JS_GET_ELEM => (
                js::get_elem as *const (),
                Some(Slot(ins.c())),
                None,
                Some(ins.a()),
            ),
            Op::JS_SET_ELEM => (
                js::set_elem as *const (),
                Some(Slot(ins.c())),
                Some(ins.a()),
                None,
            ),
            _ => return None,
        };
        Some(Self {
            helper,
            site,
            arg,
            value,
            dest,
        })
    }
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
        matches!(self, Self::And | Self::Or | Self::Xor | Self::Lshift | Self::Rshift)
    }

    /// The operation and shape of `op`, when it has a template.
    pub(super) const fn of(op: Op) -> Option<(Self, Form)> {
        Some(match op {
            Op::ADDVV | Op::IADDVV => (Self::Add, Form::Vv),
            Op::SUBVV | Op::ISUBVV => (Self::Sub, Form::Vv),
            Op::MULVV | Op::IMULVV => (Self::Mul, Form::Vv),
            Op::TRUEDIVVV | Op::ITRUEDIVVV => (Self::TrueDiv, Form::Vv),
            Op::ADDVK | Op::IADDVK | Op::IADDVK_ONE => (Self::Add, Form::Vk),
            Op::SUBVK | Op::ISUBVK | Op::ISUBVK_ONE => (Self::Sub, Form::Vk),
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

/// A small signed delta for `x +/- k`. The shifted payload increment fits
/// AArch64's 12-bit immediate shifted by 12, and x86-64's signed imm32.
pub(super) fn small_delta(op: Arith, right: Option<Value>) -> Option<(i32, f64)> {
    let value = right.filter(|v| v.is_int())?.as_int();
    let delta = match op {
        Arith::Add => value,
        Arith::Sub => -value,
        _ => return None,
    };
    (delta.unsigned_abs() < 128).then_some((delta as i32, value as f64))
}

/// Decode the evaluation order without swapping a rich comparison's operator.
pub(super) fn compare_operands(ins: Ins, flags: CmpFlags, constant: bool) -> (Operand, Operand) {
    let other = if constant { Operand::K(ins.b()) } else { Operand::R(ins.b()) };
    flags.operands(Operand::R(ins.a()), other)
}

/// A value comparison and its original operands, including either-sided constants.
pub(super) fn value_cmp(op: Op, ins: Ins, words: &[Ins], pc: usize) -> Option<(CmpOp, (Operand, Operand))> {
    if op == Op::CMP_K {
        let flags = CmpFlags::from_u8(u8::try_from(words.get(pc + 1)?.bits()).ok()?)?;
        return Some((flags.op(), flags.operands(Operand::R(ins.b()), Operand::K(ins.c()))));
    }
    let cmp = match op {
        Op::CMP_EQ => CmpOp::Eq,
        Op::CMP_NE => CmpOp::Ne,
        Op::CMP_LT => CmpOp::Lt,
        Op::CMP_LE => CmpOp::Le,
        Op::CMP_GT => CmpOp::Gt,
        Op::CMP_GE => CmpOp::Ge,
        Op::CMP_IS => CmpOp::Is,
        Op::CMP_IS_NOT => CmpOp::IsNot,
        Op::CMP_IN => CmpOp::In,
        Op::CMP_NOT_IN => CmpOp::NotIn,
        _ => return None,
    };
    Some((cmp, (Operand::R(ins.b()), Operand::R(ins.c()))))
}

/// Which side of an equality with literal `None` supplies the dynamic operand.
pub(super) fn none_comparison(code: Gc<Code>, op: CmpOp, left: Operand, right: Operand) -> Option<bool> {
    if !matches!(op, CmpOp::Eq | CmpOp::Ne) {
        return None;
    }
    match (left, right) {
        (Operand::R(_), Operand::K(k)) if code.consts().get(k) == Some(&Value::NONE) => Some(true),
        (Operand::K(k), Operand::R(_)) if code.consts().get(k) == Some(&Value::NONE) => Some(false),
        _ => None,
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

/// [`vm::code::IterCache::fusion`]: the item register is dead after the loop body's `UNPACK`.
const FUSION_DEAD: u8 = 1;

/// The `UNPACK` targets (first, count) the `ITER_NEXT_NATIVE` at `pc` writes its rows into,
/// as the interpreter fuses them: a narrow instruction (`len` 2) whose loop `target` is a
/// narrow `UNPACK` of its item register into at most [`super::FUSED_ROW`] targets, its
/// iterator site's verdict "item dead". A verdict still unknown (the site never ran a row)
/// or "live" fuses nothing: the item and the `UNPACK` run as written.
pub(super) fn fused_row(
    input: &Input<'_>,
    pc: usize,
    len: usize,
    target: usize,
) -> Option<(usize, usize)> {
    let ins = input.canon[pc];
    let unpack = *input.canon.get(target)?;
    let dead = input
        .code
        .iter_sites()
        .get(ins.c())
        .is_some_and(|site| site.fusion == FUSION_DEAD);
    (len == 2
        && dead
        && unpack.op() == Some(Op::UNPACK)
        && unpack.b() == ins.a()
        && unpack.c() <= super::FUSED_ROW
        && target + 1 < input.canon.len())
    .then(|| (unpack.a(), unpack.c()))
}

/// Whether the inline `ITER_NEXT_GEN` frame builder may use Python's implicit
/// send value. JS callers dispatch to the VM to select the operand by language.
pub(super) fn python_iter_resume(input: &super::Input<'_>) -> bool {
    !input.code.has_flags(compiler::CodeFlags::JS)
}

/// The VM's cached certificate for narrow `AITER_NEXT; LOAD_NONE; SEND; YIELD`
/// delegation. Read it on each entry: the VM validates the operands when the
/// first exact async generator with initialized hooks reaches this site.
pub(super) fn async_fusion(input: &Input<'_>, pc: usize, len: usize, ins: Ins) -> Option<usize> {
    if len != 2 || pc + 5 >= input.canon.len()
        || input.code.has_flags(compiler::CodeFlags::JS)
    {
        return None;
    }
    let site = input.code.iter_sites().get(ins.c())?;
    Some((&raw const site.fusion).addr())
}

/// Narrow JS async-generator yields that can switch between scheduler-owned frames
/// without stepping the interpreter. For a primitive await adjacent to its value
/// yield, use the latter's live image, PC and send destination.
pub(super) fn job_yield_plan(code: Gc<Code>, pc: usize, len: usize) -> Option<(u32, u32, Ins)> {
    use compiler::opflags::{YIELD_JS_AWAIT, YIELD_JS_AWAIT_CALL_ITEM, YIELD_JS_AWAIT_NEXT_ITEM, YIELD_VALUE};
    if len != 1 || !code.has_flags(compiler::CodeFlags::JS) || !code.has_flags(compiler::CodeFlags::ASYNC_GENERATOR) {
        return None;
    }
    let ins = code.canon()[pc];
    let (pc, effective) = match ins.c() as u32 {
        YIELD_JS_AWAIT => {
            let next = *code.canon().get(pc + 1)?;
            if next.op_byte() != Op::YIELD as u8 || next.c() as u32 != YIELD_VALUE || next.a() != ins.b() {
                return None;
            }
            (pc + 1, next)
        }
        YIELD_JS_AWAIT_CALL_ITEM | YIELD_JS_AWAIT_NEXT_ITEM => (pc, ins),
        _ => return None,
    };
    let pc = u32::try_from(pc).ok()?;
    Some((pc, code.live_top(pc).min(code.framesize()) as u32, effective))
}

/// A zero-argument builtin `next` whose private result is immediately projected.
pub(super) fn next_call_yield(
    code: Gc<Code>, next: usize, ins: Ins, callee: Value,
) -> Option<(u32, u32, Ins)> {
    if ins.c() != 0 { return None; }
    let at = vm::jit_api::marked_async_next(&code, u32::try_from(next).ok()?, ins.a(), callee)? as usize;
    if code.canon()[at].op_byte() != Op::YIELD as u8 { return None; }
    job_yield_plan(code, at, 1)
}

/// How a `YIELD` template suspends its generator (`generator::suspend`'s fast variant).
#[derive(Clone, Copy, Debug)]
pub(super) struct YieldPlan {
    /// The image slots live at the `YIELD` (copied, and the image's new top).
    pub(super) live: usize,
    /// Where the next resume continues: the next instruction, or the `SEND` two words before
    /// a delegated `YIELD`.
    pub(super) resume: usize,
    /// Registration for finalization must already have occurred.
    pub(super) needs_registration: bool,
    /// A plain async-generator yield: only the direct async-for resumer qualifies.
    pub(super) async_for: bool,
}

/// The template plan of the narrow `YIELD` at `pc` (`len` 1) of a generator's code: at most
/// [`vm::generator::LEAF_SLOTS`] live slots, as the fast variant; `None` otherwise
/// (coroutines and delegated async-generator yields take the generic step).
pub(super) fn yield_plan(code: Gc<Code>, pc: usize, len: usize) -> Option<YieldPlan> {
    let flag = code.canon()[pc].c();
    let async_for = code.has_flags(compiler::CodeFlags::ASYNC_GENERATOR)
        && !code.has_flags(compiler::CodeFlags::JS)
        && flag == compiler::opflags::YIELD_VALUE as usize;
    if len != 1 || !(async_for || code.has_flags(compiler::CodeFlags::GENERATOR)) {
        return None;
    }
    let at = u32::try_from(pc).ok()?;
    let live = code.live_top(at).min(code.framesize());
    if live > vm::generator::LEAF_SLOTS {
        return None;
    }
    let resume = if flag == compiler::opflags::YIELD_DELEGATED as usize {
        pc.checked_sub(2)?
    } else {
        pc + 1
    };
    Some(YieldPlan {
        live,
        resume,
        // JS bodies never register (`vm::generator::finalize` drops them as JS does).
        needs_registration: async_for
            || (!code.has_flags(compiler::CodeFlags::JS) && code.handler_at(at).is_some()),
        async_for,
    })
}

/// Whether the canonical opcode `canonical` has quickened forms: a word of such a family under
/// an anchor byte runs the byte the anchor saved (the site may have been requickened since
/// compilation), any other word its canonical form.
pub(super) fn quickened_family(canonical: Op) -> bool {
    /// Per opcode byte: whether another opcode quickens to it.
    const FAMILIES: [bool; 256] = {
        let mut families = [false; 256];
        let mut index = 0;
        while index < Op::ALL.len() {
            let op = Op::ALL[index];
            if op as u8 != op.canonical() as u8 {
                families[op.canonical() as usize] = true;
            }
            index += 1;
        }
        families
    };
    FAMILIES[canonical as usize]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_offsets_address_the_placed_thread() {
        let mut interpreter = vm::Interpreter::new(vm::VmConfig::default()).expect("interpreter");
        let vm = interpreter.main_context_mut();
        let th = vm.thread_ptr();
        let at = |offset: i64| th.cast::<u8>().wrapping_add(offset as usize).addr();
        assert_eq!(at(TH_PC), (&raw const vm.rt.th.pc).addr());
        assert_eq!(at(TH_BASE), (&raw const vm.rt.th.base).addr());
        assert_eq!(at(TH_POLL), (&raw const vm.rt.th.poll).addr());
        assert_eq!(at(TH_DEPTH), (&raw const vm.rt.th.depth).addr());
        assert_eq!(at(TH_STACK_END), (&raw const vm.rt.th.stack_end).addr());
        assert_eq!(at(TH_HIGH_WATER), (&raw const vm.rt.th.high_water).addr());
        assert_eq!(at(TH_LIMIT), (&raw const vm.rt.th.recursion_limit).addr());
        assert_eq!(at(ALLOWED), (&raw const vm.baseline_allowed).addr());
        assert_eq!(at(TH_WORD), vm.jit_local.baseline_word.as_ptr().addr());

        let entry = vm::ExcEntry::unlinked();
        // SAFETY: the placed block is live and the entry stays at this address until popped.
        unsafe { vm.push_handled(&entry) };
        // SAFETY: these offsets are backed by the block layouts checked above.
        let top = unsafe {
            th.cast::<u8>()
                .add(TH_EXC_TOP as usize)
                .cast::<*const vm::ExcEntry>()
                .read()
        };
        vm.pop_handled(&entry);
        assert_eq!(top, &raw const entry);
        // SAFETY: the interpreter link is initialized when the block is placed.
        let shared = unsafe {
            th.cast::<u8>()
                .add(TH_INTERP as usize)
                .cast::<*mut ()>()
                .read()
        };
        assert_eq!(shared, vm.interpreter_ptr().cast());
        let latin1 = shared.cast::<u8>().wrapping_add(INTERP_LATIN1 as usize);
        assert_eq!(
            latin1.addr(),
            vm.rt.shared().consts.latin1_chars.as_ptr().addr()
        );
    }
}

/// Receiver-first Array.prototype method, chosen by immutable definition, not its name.
pub(super) fn array_target(callee: Value) -> Option<(vm::js_runtime::JsLeaf, &'static objects::MethodDef)> {
    use vm::js_runtime::JsLeaf::*;
    let objects::descr::NativeEntry::Bound { def, bound } = objects::descr::native_entry(callee)? else { return None };
    let leaf = vm::js_runtime::JsLeaf::of(callee)?;
    (bound.is_none() && matches!(leaf, ArrayIndexOf | ArrayLastIndexOf | ArrayIncludes | ArrayShift | ArrayUnshift))
        .then_some((leaf, def))
}

/// No allocation or guest code. The baseline template checked the callee and definition;
/// a decline returns to the interpreter at the original call (before any mutation).
pub(super) unsafe extern "C" fn array_window(
    th: *mut Thread, leaf: vm::js_runtime::JsLeaf, window: *const Value, nargs: usize,
) -> u64 {
    use vm::js_runtime::JsLeaf::*;
    // SAFETY: emitted from a valid receiver-first call window of the running thread.
    let (vm, args) = unsafe { (VmThread::from_thread(th), core::slice::from_raw_parts(window.add(1), nargs)) };
    if vm.tracing_active() { return UNBOUND; }
    // SAFETY: the first slot is this.
    let this = unsafe { *window };
    if matches!(leaf, ArrayShift | ArrayUnshift) {
        leaf.dense_front(&mut vm.rt, this, args).to_bits()
    } else {
        leaf.dense_search(this, args.first().copied().unwrap_or(Value::UNDEFINED),
            args.get(1).copied().unwrap_or(Value::MISSING)).to_bits()
    }
}

/// The definition and sig of a cached native callee whose typed entry (ADR 0184) a call site
/// calls with its `count` positional window values: a builtin function, or a method
/// descriptor when `receiver_guarded` (the site guards the receiver's exact type version,
/// which passed the descriptor's receiver check at warm-up). `None` keeps the generic call.
pub(super) fn typed_target(
    callee: Value,
    count: usize,
    receiver_guarded: bool,
) -> Option<(&'static objects::MethodDef, &'static objects::NativeSig)> {
    use objects::descr::NativeEntry;
    if crate::helpers::typed::disabled() {
        return None;
    }
    let def = match objects::descr::native_entry(callee)? {
        NativeEntry::Bound { def, .. } => def,
        NativeEntry::Unbound { def, .. } if receiver_guarded => def,
        NativeEntry::Unbound { .. } => return None,
    };
    let sig = def.sig?;
    let valid = sig.args.len() == count
        && crate::helpers::typed::effects(sig).is_some()
        && crate::helpers::typed::fits(sig);
    valid.then_some((def, sig))
}

/// The definition of a cached native callee whose leaf body (`MethodDef::as_leaf`, ADR 0223)
/// a call site may call through [`leaf_window`] with its `count` window values (a method
/// descriptor's receiver first): one with a leaf declaration taking that many arguments.
/// `None` keeps the generic call. The kinds are checked per call, by the helper.
pub(super) fn leaf_target(callee: Value, count: usize) -> Option<&'static objects::MethodDef> {
    use objects::descr::NativeEntry;
    let (def, args) = match objects::descr::native_entry(callee)? {
        NativeEntry::Bound { def, .. } => (def, count),
        NativeEntry::Unbound { def, .. } => (def, count.checked_sub(1)?),
    };
    let leaf = def.leaf?;
    ((leaf.args.is_empty() || args <= leaf.args.len()) && objects::descr::def_takes(def, args)).then_some(def)
}

/// Whether a leaf call of `def` neither allocates, raises, writes, releases the GIL nor
/// runs Python callbacks, so the site publishes no `pc` and needs no tier check after it.
pub(super) fn leaf_quiet(def: &objects::MethodDef) -> bool {
    use objects::SigEffects;
    def.leaf.is_some_and(|leaf| {
        !leaf.effects.contains(SigEffects::ALLOCATES)
            && !leaf.effects.contains(SigEffects::THROWS)
            && !leaf.effects.contains(SigEffects::WRITES)
            && !leaf.effects.contains(SigEffects::YIELDS)
            && !leaf.effects.contains(SigEffects::CALLBACKS)
    })
}

/// The leaf call of the native `callee` (whose definition word the site checked against
/// [`leaf_target`]'s) with the `count` values at `window`: its body's result, `Value::ERR`
/// with the exception pending, or `UNBOUND` (nothing ran: the generic call follows) when a
/// receiver or argument is of no declared kind, the arity does not fit or a tracing function
/// is active.
///
/// # Safety
/// `th` is the running thread; `window` holds `count` values of its published frame.
pub(super) unsafe extern "C" fn leaf_window(th: *mut Thread, callee: Value, window: *const Value, count: usize) -> u64 {
    use objects::descr::{self, NativeEntry};
    // SAFETY: emitted from a valid call window of the running thread.
    let (vm, window) = unsafe { (VmThread::from_thread(th), core::slice::from_raw_parts(window, count)) };
    if vm.tracing_active() {
        return UNBOUND;
    }
    let rt = &mut vm.rt;
    let (def, receiver, args) = match descr::native_entry(callee) {
        Some(NativeEntry::Bound { def, bound }) => (def, bound, window),
        Some(NativeEntry::Unbound { def, owner }) => {
            let Some((&receiver, args)) = window.split_first() else { return UNBOUND };
            if !def.any_receiver && !descr::receiver_fits(rt.type_of(receiver), owner) {
                return UNBOUND;
            }
            (def, receiver, args)
        }
        None => return UNBOUND,
    };
    if !def.leaf.is_some_and(|leaf| leaf.accepts(rt, args)) {
        return UNBOUND;
    }
    descr::call_def(rt, def, receiver, args).map_or(UNBOUND, objects::to_abi)
}

/// The fixed words of a literal between its GC header and its inline values.
#[derive(Clone, Copy, Debug)]
pub(super) struct LiteralPayload {
    words: [u64; LIST_WORDS],
    len: usize,
    items_word: Option<usize>,
}

impl LiteralPayload {
    fn new<const N: usize>(words: [u64; N]) -> Self {
        let mut payload = Self { words: [0; LIST_WORDS], len: N, items_word: None };
        payload.words[..N].copy_from_slice(&words);
        payload
    }

    /// The fixed words, marked `true` when the word is an offset from the object start.
    pub(super) fn words(&self) -> impl Iterator<Item = (u64, bool)> + '_ {
        self.words[..self.len].iter().copied().enumerate()
            .map(|(index, word)| (word, self.items_word == Some(index)))
    }

    /// Byte offset of the inline values from the start of the object.
    pub(super) fn items_offset(&self) -> usize {
        GcHeader::SIZE + 8 * self.len
    }
}

/// A nonempty tuple's or inline list's size and payload, as its slice constructor makes it.
pub(super) fn sequence_layout(tuple: bool, count: usize) -> Option<(usize, LiteralPayload)> {
    if count == 0 {
        return None;
    }
    if tuple {
        const _: () = assert!(
            Tuple::LEN_OFFSET == GcHeader::SIZE && Tuple::ITEMS_OFFSET == GcHeader::SIZE + 8
        );
        let size = Tuple::ITEMS_OFFSET.checked_add(count.checked_mul(size_of::<Value>())?)?;
        Some((size, LiteralPayload::new([count as u64])))
    } else {
        let fresh = list::fresh_layout(count)?;
        Some((fresh.size, LiteralPayload {
            words: fresh.words,
            len: LIST_WORDS,
            items_word: fresh.items_word,
        }))
    }
}

/// The size-class cursor and initial words of a literal with inline values.
#[derive(Clone, Copy, Debug)]
pub(super) struct LiteralAlloc {
    /// The size class's cursor (`gc::Cursor`).
    pub cursor: u64,
    /// The size class's slot bytes.
    pub bytes: u64,
    /// The result's boxed value tag.
    pub tag: u64,
    /// The two header words.
    header: [u64; 2],
    /// The words between the header and the inline values.
    pub payload: LiteralPayload,
}

impl LiteralAlloc {
    /// The header and fixed payload words, including any object-relative pointer.
    pub(super) fn words(&self) -> impl Iterator<Item = (u64, bool)> + '_ {
        self.header.into_iter().map(|word| (word, false)).chain(self.payload.words())
    }
}

/// The inline allocation for the literal built by `op`, when its items fit a small slot.
pub(super) fn literal_alloc(
    input: &Input<'_>,
    op: Op,
    template: Option<Value>,
    count: usize,
) -> Option<LiteralAlloc> {
    if input.heap.is_null() {
        return None;
    }
    let (kind, ty, size, aux, payload) = match op {
        Op::BUILD_DICT_SHAPE => {
            const _: () = assert!(
                Dict::MODE_OFFSET == GcHeader::SIZE
                    && Dict::LITERAL_OWNER_OFFSET == Dict::MODE_OFFSET + 8
                    && Dict::INLINE_VALUES_OFFSET == Dict::LITERAL_OWNER_OFFSET + 8
            );
            let plan = objects::dict::prepared_literal_plan(Gc::<objects::dict::FrozenDict>::downcast(template?)?)?;
            if plan.count != count {
                return None;
            }
            let flags = u64::from(plan.mode)
                | (u64::from(plan.shape) << (8 * (Dict::SHAPE_OFFSET - Dict::MODE_OFFSET)));
            let payload = LiteralPayload::new([flags, plan.template.to_bits()]);
            (ObjKind::Dict, input.dict_type, plan.bytes, u32::try_from(plan.capacity).ok()?, payload)
        }
        Op::BUILD_TUPLE | Op::BUILD_LIST => {
            let tuple = op == Op::BUILD_TUPLE;
            let (size, payload) = sequence_layout(tuple, count)?;
            let (kind, ty) = if tuple { (ObjKind::Tuple, input.tuple_type) } else { (ObjKind::List, input.list_type) };
            (kind, ty, size, 0, payload)
        }
        _ => return None,
    };
    let class = gc::SizeClass::for_size(size)?;
    let ty = core::ptr::with_exposed_provenance_mut::<abi::OpaqueType>(ty);
    let mut header = gc::Heap::header_words(ty, kind, class.layout());
    header[1] |= u64::from(aux) << (8 * (GcHeader::AUX_OFFSET - 8));
    // SAFETY: the runtime's heap outlives every compilation; only a cursor address is read.
    let heap = unsafe { &*input.heap };
    Some(LiteralAlloc {
        cursor: heap.cursor_addr(class, kind).addr() as u64,
        bytes: class.bytes() as u64,
        tag: (TAG_BASE + kind.exact_value_kind() as u64) << 47,
        header,
        payload,
    })
}

/// The [`NewPlan`] of the class-call site `site` of the compiled code.
pub(super) fn new_plan(input: &Input<'_>, site: &CallCache) -> Option<*const NewPlan> {
    if input.new_plans.is_null() {
        return None;
    }
    let index = input.code.call_sites().iter().position(|entry| core::ptr::eq(entry, site))?;
    // SAFETY: the record holds one plan per call site of the code.
    Some(unsafe { input.new_plans.add(index) })
}
