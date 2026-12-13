//! The arm64 templates and runtime stubs of the baseline tier (docs/design/baseline-tier.md
//! §4, §5).
//!
//! Registers: BASE `x21`, KBASE `x22`, the thread's dispatch table `x23` (0 inside the
//! trampoline), TH `x24` (the threaded handlers' own registers, all callee-saved in AAPCS64),
//! the tier's [`Shared`] block `x19`. At a function exit `x20`/`x25` become the handler's `pc`
//! and `ins`. Every other register is a scratch register of one template.
//!
//! A function's code starts with three veneers (`b transfer`, `b exit_continue`, `b leave`),
//! so the conditional branches of its templates reach the runtime stubs and no instruction
//! starts at offset 0 (a zero map entry means "no instruction"). Then come the instructions in
//! bytecode order, then their slow paths.

use core::hint::{cold_path, likely, unlikely};

use compiler::CellSource;

use abi::{
    BranchSense, CmpFlags, CmpOp, Entry, FrameInfo, FrameKind, Ins, ObjKind, Op, Thread, Value,
};
use objects::descr::BoundMethod;
use objects::string::Str;
use vm::code::CallCache;
use vm::cpu_profile::Charge;
use vm::jit_api::CompiledLeaf;

use super::plan::*;
use super::{
    Assembled, Cold, Far, ITER_EXHAUSTED, ITER_ITEM, ITER_MISS, ITER_ROW, Input, RECOMPILE_MISSES,
    RuntimeOffsets, STEP_INTERPRET, STEP_TRANSFER, SampleFn, Shared, TraceFn, allocate_instance, allocate_instance_planned, NewPlan,
    anchored_byte, build_list, build_tuple, dict_item, dict_leaf, dict_remove, dict_store,
    enter_trace, exc_match, get_iter, instruction_len, iter_native, js, list_append, make_function,
    membership, recompile, record_offsets, sample, service, step,
};
use isa::arm64::{
    self as a, AddSub, Addr, BitfieldAlias, BranchReg, CcmpOperand, Cond, CondSel, EmitError,
    FpInt, Fpr, Gpr, IndexExt, IntMem, Logic, MoveWide, PairAddr, PairOp, Shift, Width,
};
use objects::{Gc, SigArg, SigEffects, SigRet};

use crate::helpers::typed::int_range;

mod region;

/// This host has a baseline backend.
pub const SUPPORTED: bool = true;

/// `x<n>`.
const fn reg(n: u8) -> Gpr {
    match Gpr::x(n) {
        Some(reg) => reg,
        None => panic!("register number out of range"),
    }
}

const X0: Gpr = reg(0);
const X1: Gpr = reg(1);
const X2: Gpr = reg(2);
const X3: Gpr = reg(3);
const X4: Gpr = reg(4);
const X5: Gpr = reg(5);
const X6: Gpr = reg(6);
const X7: Gpr = reg(7);
const X8: Gpr = reg(8);
const X9: Gpr = reg(9);
const X10: Gpr = reg(10);
const X11: Gpr = reg(11);
const X12: Gpr = reg(12);
const X13: Gpr = reg(13);
const X14: Gpr = reg(14);
const X15: Gpr = reg(15);
const X16: Gpr = Gpr::X16;
const X17: Gpr = Gpr::X17;
/// The tier's [`Shared`] block.
const SHARED: Gpr = Gpr::X19;
/// The handler's `pc` register at an exit.
const HPC: Gpr = Gpr::X20;
/// `BASE`.
const BASE: Gpr = reg(21);
/// `KBASE`.
const KBASE: Gpr = reg(22);
/// The dispatch table (0 in trampoline activations).
const TABLE: Gpr = reg(23);
/// The running thread.
const TH: Gpr = reg(24);
/// The handler's `ins` register at an exit.
const INS: Gpr = reg(25);

const X: Width = Width::X;

/// `d<n>`.
const fn freg(n: u8) -> Fpr {
    match Fpr::d(n) {
        Some(reg) => reg,
        None => panic!("register number out of range"),
    }
}

const D0: Fpr = freg(0);
const D1: Fpr = freg(1);
const D2: Fpr = freg(2);
const D16: Fpr = freg(16);
const D17: Fpr = freg(17);
const W: Width = Width::W;

/// `-RUN_STOP` as an unsigned immediate (`cmn x0, #RUN_STOP_NEG` tests for it).
const RUN_STOP_NEG: u32 = (u64::MAX - vm::jit_api::RUN_STOP + 1) as u32;
/// The largest slot offset a scaled `ldr`/`str` reaches.
const MAX_SLOT_BYTES: usize = 4095 * 8;

const _: () = assert!(size_of::<Entry>() == 8, "dispatch entries are one word");
const _: () = assert!(
    TH_BASE == TH_PC + 8,
    "a generic step loads pc and base as a pair"
);
const _: () = assert!(RANGE_STEP == RANGE_CURRENT + 8, "range state load pair");
const _: () = assert!(
    objects::dict::MODE_GENERAL == 1,
    "the inline dict probe tests the general mode as bit 0"
);
const _: () = assert!(
    SHARED_RUNNING == 0,
    "slots find the shared block through `running`"
);
const _: () = assert!(RET == CALLER_BASE + 8 && INFO == FUNC + 8 && K_ARITY == K_ENTRY + 8);
const _: () = assert!(
    TH_HIGH_WATER == TH_STACK_END + 8
        && TH_STACK_END >= 0
        && TH_STACK_END <= 504
        && TH_STACK_END % 8 == 0,
    "ENTER loads stack_end and high_water as a pair"
);
const _: () = assert!(
    record_offsets::NBYTES == record_offsets::WORDS + 8,
    "transfer loads words and nbytes as a pair"
);
const _: () = assert!(
    NewPlan::BYTES_OFFSET == NewPlan::CURSOR_OFFSET + 8,
    "call_class loads cursor and bytes as a pair"
);
const _: () = assert!(vm::quicken::POISON == u32::MAX, "POISON tested via cmn #1");
const _: () = assert!(ALLOWED >= 0 && ALLOWED <= 4095, "TH-relative byte load");
const _: () = assert!(TH_INTERP >= 0 && TH_INTERP <= 4095 * 8 && TH_INTERP % 8 == 0);
const _: () = assert!(TH_WORD >= 0 && TH_WORD <= 4095 * 8 && TH_WORD % 8 == 0);
const _: () = assert!(TH_EXC_TOP >= 0 && TH_EXC_TOP <= 4095 * 8 && TH_EXC_TOP % 8 == 0);

/// A section of a function's code.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Section {
    /// The instructions, in bytecode order.
    Hot,
    /// Slow paths and back edges.
    Cold,
}

/// A position in the code, bound once.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Label(usize);

/// What a branch reaches.
#[derive(Clone, Copy, Debug)]
enum Target {
    /// A label of this code.
    Label(Label),
    /// A runtime stub (linked when the code is placed).
    Far(Far),
}

/// What an instruction [`Asm::finish`] patches refers to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fixup {
    /// A label of this code (a branch).
    Label(Label),
    /// An entry of the constant pool after the code (`ldr xt, literal`).
    Pool(usize),
}

impl Fixup {
    /// The flag of a packed pool entry.
    const POOL: u32 = 1 << 31;

    /// The label's index, or the pool entry's with [`Self::POOL`] (both far below 2^31).
    const fn pack(self) -> u32 {
        match self {
            Self::Label(label) => label.0 as u32,
            Self::Pool(index) => index as u32 | Self::POOL,
        }
    }

    const fn unpack(packed: u32) -> Self {
        if packed & Self::POOL != 0 {
            Self::Pool((packed & !Self::POOL) as usize)
        } else {
            Self::Label(Label(packed as usize))
        }
    }
}

/// A forward assembler with two sections and labels.
#[derive(Debug)]
struct Asm {
    hot: Vec<u32>,
    cold: Vec<u32>,
    section: Section,
    /// Per label: its word in its section, [`COLD_LABEL`] set for the cold one
    /// ([`UNBOUND_LABEL`]: none).
    labels: Vec<u32>,
    /// The branches to labels and the literal loads: per instruction, its word in its
    /// section ([`COLD_LABEL`] set for the cold one) and its target ([`Fixup::pack`]).
    fixups: Vec<(u32, u32)>,
    /// The branches to runtime stubs.
    far: Vec<(usize, Far)>,
    /// The 64-bit constants literal loads read, placed after the code.
    pool: Vec<u64>,
    ok: bool,
    /// Every test-bit branch as the inverse test over an unconditional `b`
    /// ([`Self::tbz`]): for a function whose code is too long for `tbz`'s ±32 KiB.
    long_tests: bool,
}

/// Why [`Asm::finish`] made no code.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Unfinished {
    /// A test-bit branch's target lies beyond its ±32 KiB: assembling again with
    /// [`Asm::long_tests`] reaches it.
    TestRange,
    /// Anything else.
    Other,
}

/// What [`Asm::finish`] returns: the code bytes, the label positions (in words), the runtime
/// branches (in bytes) and the length before the constant pool.
type Finished = (Vec<u8>, Vec<u32>, Vec<(usize, Far)>, usize);

/// The assembler's buffers, reused by a thread's next compilation ([`Asm::for_words`]).
#[derive(Default)]
struct Scratch {
    hot: Vec<u32>,
    cold: Vec<u32>,
    labels: Vec<u32>,
    fixups: Vec<(u32, u32)>,
}

impl Scratch {
    /// Buffers above this many elements are freed rather than kept.
    const MAX_KEPT: usize = 1 << 14;

    /// Keeps `self`'s buffers (cleared) for the thread's next compilation; the large ones,
    /// and those of a thread whose scratch is already full, are freed.
    fn keep(self) {
        fn take<T>(kept: &mut Vec<T>, mut buffer: Vec<T>) {
            if kept.capacity() == 0 && buffer.capacity() <= Scratch::MAX_KEPT {
                buffer.clear();
                *kept = buffer;
            }
        }
        SCRATCH.with_borrow_mut(|scratch| {
            take(&mut scratch.hot, self.hot);
            take(&mut scratch.cold, self.cold);
            take(&mut scratch.labels, self.labels);
            take(&mut scratch.fixups, self.fixups);
        });
    }
}

thread_local! {
    static SCRATCH: core::cell::RefCell<Scratch> = const {
        core::cell::RefCell::new(Scratch {
            hot: Vec::new(),
            cold: Vec::new(),
            labels: Vec::new(),
            fixups: Vec::new(),
        })
    };
}

/// [`Asm::labels`]: the flag of a cold-section position, and an unbound label.
const COLD_LABEL: u32 = 1 << 31;
const UNBOUND_LABEL: u32 = u32::MAX;
/// [`Asm::far`]: the flag of a cold-section position.
const COLD_FAR: usize = 1 << (usize::BITS - 1);

/// [`a::imm_sequence`] (its words and length) through a per-thread cache of recent constants:
/// the sequence depends only on the value but for the destination register, the low five
/// bits of every one of its words.
fn imm_sequence(rd: Gpr, value: u64) -> Result<([u32; 4], usize), EmitError> {
    const SLOTS: usize = 512;
    thread_local! {
        static CACHE: core::cell::UnsafeCell<[(u64, u8, [u32; 4]); SLOTS]> =
            const { core::cell::UnsafeCell::new([(0, 0, [0; 4]); SLOTS]) };
    }
    if value.wrapping_sub(1) < 0xffff {
        // A nonzero halfword: `movz wd, #value`.
        return Ok(([a::move_wide(MoveWide::Movz, W, rd, value as u16, 0)?, 0, 0, 0], 1));
    }
    let code = rd.code_zr()?;
    let slot = (value.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 55) as usize % SLOTS;
    let (len, words) = CACHE.with(|cache| {
        // SAFETY: the cache is this thread's, and nothing else runs while this borrows it.
        let entry = unsafe { &mut (*cache.get())[slot] };
        if entry.1 == 0 || entry.0 != value {
            let sequence = a::imm_sequence(X0, value)?;
            let mut words = [0; 4];
            words[..sequence.len()].copy_from_slice(sequence.words());
            *entry = (value, sequence.len() as u8, words);
        }
        Ok((usize::from(entry.1), entry.2))
    })?;
    // Words past `len` are not part of the sequence.
    Ok((words.map(|word| word | code), len))
}

/// Byte offsets of the layout way of a property read's site (`js::shared_word`).
const JS_SLOT_LAYOUT: i64 = core::mem::offset_of!(js::Site, layout) as i64;
const JS_SLOT_LAYOUT_INDEX: i64 = core::mem::offset_of!(js::Site, layout_index) as i64;
const JS_SLOT_LAYOUT_ACCESSOR: i64 = core::mem::offset_of!(js::Site, layout_accessor) as i64;
/// Byte offset of a compact dict's owner word.
const DICT_LITERAL_OWNER: i64 = objects::dict::Dict::LITERAL_OWNER_OFFSET as i64;
/// The mode byte of a receiver sharing its layout's descriptors, its buffer bit set.
const SHARED_BUFFERED_MODE: u8 = objects::dict::SHARED_ACCESSOR_MODE | objects::dict::MODE_BUFFERED_VALUES;

/// Distance of a tagged high field (`bits >> 47`) from the end of the 17-bit space.
const fn tag_distance(hi: u64) -> u32 {
    ((1 << 17) - hi) as u32
}

impl Asm {
    /// Projected string slots reload from the receiver; only unique keys versions may
    /// dereference a cached slot pointer. X1..X4 remain live on a miss: `probe` for a
    /// receiver the hash read may still answer, `helper` for one only the leaf can.
    fn js_dict_slot(&mut self, store: bool, shared_load: bool, probe: Label, helper: Label) {
        let (versioned, access) = (self.label(), self.label());
        self.tag(X6, X2);
        self.cmp_tag(X6, DICT_HI);
        self.b_cond(Cond::Ne, probe);
        self.put(a::logical_imm(Logic::And, X, X5, X2, Value::PAYLOAD_MASK));
        if shared_load {
            let private = self.label();
            self.js_shared_load(private, None);
            self.bind(private);
        }
        self.mem(IntMem::Ldrh, X6, X5, DICT_SHAPE);
        self.put(a::logical_imm(Logic::And, W, X6, X6, u64::from(STRING_SHAPE_MASK)));
        self.cbz(false, W, X6, versioned);
        self.mem(IntMem::LdrW, X7, X1, JS_SLOT_SHAPE);
        self.put(a::cmp(W, X6, X7, Shift::Lsl, 0));
        self.b_cond(Cond::Ne, probe);
        self.js_values_base(X6, X6, EXTERNAL_VALUES);
        self.mem(IntMem::LdrW, X7, X1, JS_SLOT_INDEX);
        self.put(a::add_shifted(AddSub::Add, X, X6, X6, X7, Shift::Lsl, 3));
        self.b(Target::Label(access));
        self.bind(versioned);
        self.mem(IntMem::LdrW, X6, X1, JS_SLOT_VERSION);
        if shared_load {
            // A receiver sharing its layout's descriptors has neither a shape nor a version:
            // its mode byte (with or without the buffer bit) and owner word name the layout
            // the site resolved a data entry on (`js::shared_word`).
            let keyed = self.label();
            self.cbz(true, W, X6, keyed);
            self.mem(IntMem::Ldrb, X7, X5, DICT_MODE);
            self.put(a::logical_imm(Logic::Orr, W, X6, X7, u64::from(objects::dict::MODE_BUFFERED_VALUES)));
            self.put(a::cmp_imm(W, X6, u32::from(SHARED_BUFFERED_MODE), false));
            self.b_cond(Cond::Ne, probe);
            self.ldr(X6, X5, DICT_LITERAL_OWNER);
            self.put(a::logical_imm(Logic::And, X, X6, X6, Value::PAYLOAD_MASK));
            self.ldr(X8, X1, JS_SLOT_LAYOUT);
            self.put(a::cmp(X, X6, X8, Shift::Lsl, 0));
            self.b_cond(Cond::Ne, probe);
            // An accessor's getter is the helper's to prepare.
            self.mem(IntMem::LdrW, X8, X1, JS_SLOT_LAYOUT_ACCESSOR);
            self.cbz(true, W, X8, helper);
            self.js_values_base(X6, X7, u32::from(objects::dict::MODE_BUFFERED_VALUES));
            self.mem(IntMem::LdrW, X7, X1, JS_SLOT_LAYOUT_INDEX);
            self.put(a::add_shifted(AddSub::Add, X, X6, X6, X7, Shift::Lsl, 3));
            self.b(Target::Label(access));
            self.bind(keyed);
        } else {
            self.cbz(false, W, X6, probe);
        }
        self.mem(IntMem::LdrW, X7, X5, DICT_KEYS_VERSION);
        self.put(a::cmp(W, X6, X7, Shift::Lsl, 0));
        self.b_cond(Cond::Ne, probe);
        self.ldr(X6, X1, JS_SLOT_PTR);
        if store {
            self.mem(IntMem::LdrW, X7, X1, JS_SLOT_ENTRY);
        }
        self.bind(access);
        if store {
            self.guard_indexed_store(X5, X3, X7, probe);
            // A lazy import (generic Obj tag) must invalidate the receiver's guard.
            self.tag(X7, X3);
            self.cmp_tag(X7, HEAP_HI);
            self.b_cond(Cond::Eq, probe);
            self.str(X3, X6, 0);
        } else {
            self.ldr(X0, X6, 0);
        }
    }

    fn js_values_base(&mut self, dst: Gpr, layout: Gpr, flag: u32) {
        let (inline, ready) = (self.label(), self.label());
        self.tbz(false, layout, flag.trailing_zeros(), inline);
        self.ldr(dst, X5, DICT_VALUES);
        self.b(Target::Label(ready));
        self.bind(inline);
        self.add_const(dst, X5, DICT_VALUES);
        self.bind(ready);
    }

    /// Read-only consumer of the interpreter's first PIC way. Return on a hit. An entry
    /// hint is not a shape: even on a PLAIN_TABLE the order can differ across receivers.
    fn js_shared_load(&mut self, miss: Label, hit: Option<Label>) {
        let (plain, embedded, compact) = (self.label(), self.label(), self.label());
        self.ldr(X8, X1, JS_SLOT_IC);
        self.mem(IntMem::Ldrh, X6, X8, ATTR_COUNTER);
        self.imm(X16, u64::from(vm::quicken::SPECIALISED));
        self.put(a::cmp(W, X6, X16, Shift::Lsl, 0));
        self.b_cond(Cond::Ne, miss);
        self.mem(IntMem::LdrW, X7, X8, ATTR_GUARD);
        self.cbz(false, W, X7, miss);
        self.mem(IntMem::Ldrh, X6, X5, DICT_SHAPE);
        self.mem(IntMem::LdrW, X9, X8, ATTR_INDEX);
        self.imm(X16, u64::from(JS_PLAIN_TABLE));
        self.put(a::cmp(W, X7, X16, Shift::Lsl, 0));
        self.b_cond(Cond::Eq, plain);
        self.put(a::logical_imm(Logic::And, W, X6, X6, u64::from(STRING_SHAPE_MASK)));
        self.put(a::cmp(W, X6, X7, Shift::Lsl, 0));
        self.b_cond(Cond::Ne, miss);
        self.js_values_base(X10, X6, EXTERNAL_VALUES);
        self.put(a::ldst(IntMem::LdrX, X0, Addr::Index(X10, X9, IndexExt::Lsl, true)));
        if let Some(hit) = hit { self.b(Target::Label(hit)); } else { self.put(a::branch_reg(BranchReg::Ret, Gpr::LR)); }
        self.bind(plain);
        self.put(a::cmp(W, X6, X16, Shift::Lsl, 0));
        self.b_cond(Cond::Ne, miss);
        self.mem(IntMem::Ldrb, X7, X5, DICT_MODE);
        self.add_const(X10, X5, TABLE_BASE);
        self.tbz(false, X7, objects::dict::MODE_DETACHED.trailing_zeros(), embedded);
        self.ldr(X10, X10, 0);
        self.cbz(false, X, X10, miss);
        self.bind(embedded);
        self.ldr(X11, X10, TABLE_ENTRIES_LEN);
        self.put(a::cmp(X, X9, X11, Shift::Lsl, 0));
        self.b_cond(Cond::Hs, miss);
        self.ldr(X10, X10, TABLE_ENTRIES);
        self.put(a::add_shifted(AddSub::Add, X, X10, X10, X9, Shift::Lsl, 4));
        self.tbz(false, X7, objects::dict::MODE_GENERAL.trailing_zeros(), compact);
        self.put(a::add_shifted(AddSub::Add, X, X10, X10, X9, Shift::Lsl, 3));
        self.add_const(X10, X10, 8);
        self.bind(compact);
        self.ldr(X11, X10, 0);
        self.ldr(X12, X8, ATTR_NAME);
        self.put(a::cmp(X, X11, X12, Shift::Lsl, 0));
        self.b_cond(Cond::Ne, miss);
        self.ldr(X0, X10, 8);
        if let Some(hit) = hit { self.b(Target::Label(hit)); } else { self.put(a::branch_reg(BranchReg::Ret, Gpr::LR)); }
    }

    /// Only an exact compiled function has a method-window convention fixed by these
    /// flags. Other callables take the runtime path, without staging a receiver first.
    fn js_method_window(&mut self, miss: Label) {
        let (native, store) = (self.label(), self.label());
        self.tag(X6, X0);
        self.cmp_tag(X6, FUNC_HI);
        self.b_cond(Cond::Ne, native);
        self.put(a::logical_imm(Logic::And, X, X6, X0, Value::PAYLOAD_MASK));
        self.ldr(X6, X6, FUNC_CODE);
        self.mem(IntMem::LdrW, X6, X6, vm::code::Code::FLAGS_OFFSET as i64);
        self.imm(X16, u64::from((compiler::CodeFlags::METHOD | compiler::CodeFlags::JS_THIS).bits()));
        self.put(a::logical_reg(Logic::And, W, X6, X6, X16, Shift::Lsl, 0));
        self.put(a::cmp_imm(W, X6, 0, false));
        self.b(Target::Label(store));
        // A native function takes the receiver when its definition says so; one without a
        // definition takes the runtime path.
        self.bind(native);
        self.cmp_tag(X6, HEAP_HI);
        self.b_cond(Cond::Ne, miss);
        self.put(a::logical_imm(Logic::And, X, X6, X0, Value::PAYLOAD_MASK));
        self.mem(IntMem::Ldrb, X7, X6, HDR_KIND);
        self.put(a::cmp_imm(W, X7, ObjKind::NativeFunction as u32, false));
        self.b_cond(Cond::Ne, miss);
        self.ldr(X6, X6, NATIVE_DEF);
        self.cbz(false, X, X6, miss);
        self.mem(IntMem::Ldrb, X6, X6, DEF_JS_RECEIVER);
        self.put(a::cmp_imm(W, X6, 0, false));
        self.bind(store);
        self.imm(X7, NO_SELF);
        self.put(a::cond_select(CondSel::Csel, X, X7, X7, X2, Cond::Eq));
        self.str(X7, X3, 0);
    }

    /// A first-bucket identity hit needs no layout stability across receivers. Refuse
    /// indirect tables, descriptors, lazy-import dictionaries and collisions, exactly as
    /// the authoritative dictionary lookup would before exposing an own data value.
    fn js_hash_read(&mut self, prop: bool, miss: Label) {
        self.tag(X6, X2);
        self.cmp_tag(X6, DICT_HI);
        self.b_cond(Cond::Ne, miss);
        self.put(a::logical_imm(Logic::And, X, X5, X2, Value::PAYLOAD_MASK));
        self.mem(IntMem::Ldrb, X7, X5, DICT_MODE);
        // Only the embedded string-key table. A general table can also compare non-string
        // keys; leave its lookups in the helper rather than specializing a second stride.
        let flags = objects::dict::MODE_GENERAL | objects::dict::MODE_INLINE
            | objects::dict::MODE_DETACHED | objects::dict::MODE_METADATA;
        self.imm(X16, u64::from(flags));
        self.put(a::logical_reg(Logic::And, W, X7, X7, X16, Shift::Lsl, 0));
        self.cbz(true, W, X7, miss);
        self.mem(IntMem::LdrW, X7, X5, DICT_KEYS_VERSION);
        self.put(a::cmn_imm(W, X7, 1, false));
        self.b_cond(Cond::Eq, miss);
        if prop {
            self.ldr(X8, X1, JS_SLOT_IC);
            self.ldr(X8, X8, ATTR_NAME);
        } else {
            self.tag(X6, X3);
            self.cmp_tag(X6, STR_HI);
            self.b_cond(Cond::Ne, miss);
            self.mov(X8, X3);
        }
        self.put(a::logical_imm(Logic::And, X, X6, X8, Value::PAYLOAD_MASK));
        self.ldr(X6, X6, STR_HASH);
        self.put(a::cmn_imm(X, X6, 1, false));
        self.b_cond(Cond::Eq, miss);
        self.ldr(X7, X5, DICT_SLOTS);
        self.put(a::add_imm(AddSub::Sub, X, X7, X7, 1, false));
        self.put(a::cmp_imm(X, X7, (DICT_BYTE_SLOTS - 1) as u32, false));
        self.b_cond(Cond::Hi, miss);
        self.put(a::logical_reg(Logic::And, X, X6, X6, X7, Shift::Lsl, 0));
        self.ldr(X7, X5, DICT_INDICES);
        self.put(a::ldst(IntMem::Ldrb, X6, Addr::Index(X7, X6, IndexExt::Lsl, false)));
        self.put(a::cmp_imm(W, X6, DICT_BYTE_SENTINEL, false));
        self.b_cond(Cond::Hs, miss);
        self.ldr(X7, X5, DICT_ENTRIES);
        self.put(a::add_shifted(AddSub::Add, X, X7, X7, X6, Shift::Lsl, 4));
        self.ldr(X6, X7, 0);
        self.put(a::cmp(X, X6, X8, Shift::Lsl, 0));
        self.b_cond(Cond::Ne, miss);
        self.ldr(X0, X7, 8);
    }

    /// An in-bounds immediate index of an exact Array with a dense prefix.
    /// Neither a negative property name nor an inherited hole is a raw index.
    fn guard_js_array_index(&mut self, store: bool, probe: Label) {
        self.tag(X6, X2);
        self.tag(X7, X3);
        self.cmp_tag(X6, LIST_HI);
        self.and_cmp_tag(X7, INT_HI);
        self.b_cond(Cond::Ne, probe);
        self.put(a::logical_imm(Logic::And, X, X5, X2, Value::PAYLOAD_MASK));
        self.mem(IntMem::LdrW, X7, X5, HDR_AUX);
        if store {
            self.cbz(true, W, X7, probe);
        } else {
            self.tbz(true, X7, LIST_JS_HOLES.trailing_zeros(), probe);
        }
        self.put(a::logical_imm(Logic::And, X, X6, X3, Value::PAYLOAD_MASK));
        self.ldr(X7, X5, LIST_LEN);
        self.put(a::cmp(X, X6, X7, Shift::Lsl, 0));
        self.b_cond(Cond::Hs, probe);
    }

    fn js_array_slot(&mut self, store: bool, probe: Label) {
        self.guard_js_array_index(store, probe);
        self.ldr(X7, X5, LIST_ITEMS);
        let at = Addr::Index(X7, X6, IndexExt::Lsl, true);
        if store {
            self.mem(IntMem::Ldrb, X8, X5, LIST_SORTING);
            self.cbz(true, W, X8, probe);
            self.guard_indexed_store(X5, X4, X6, probe);
            self.put(a::ldst(IntMem::StrX, X4, at));
        } else {
            self.put(a::ldst(IntMem::LdrX, X0, at));
        }
    }

    /// A typed array's (exact or subclass instance) member that the site's single
    /// `Plan::TypedMember` way pins, on the receiver in `x2` (the stub arguments are kept for
    /// `miss`): `x0` = the pinned method with the receiver staged at `[x3]` (`method`), or the
    /// live `length`/`byteLength`/`byteOffset` of a fixed-length view inside its buffer, boxed.
    /// The guards are the interpreter's: the class version, no replaced `[[Prototype]]`, no
    /// own property store (an existing `__dict__` or expando table takes `miss`), and the kind
    /// prototype's keys version and parent link.
    fn js_typed_member(&mut self, member: vm::jit_api::js_cache::TypedMemberHint, method: bool, miss: Label) {
        use crate::ir::field::Field;
        use vm::jit_api::js_cache::MetadataField;
        use vm::js_runtime::buffers::{VIEW_LENGTH_TRACKING, VIEW_PENDING, VIEW_PROTOTYPE};

        self.tag(X6, X2);
        self.cmp_tag(X6, HEAP_HI); // Kind::Obj exactly, not the heap range.
        self.b_cond(Cond::Ne, miss);
        self.put(a::logical_imm(Logic::And, X, X5, X2, Value::PAYLOAD_MASK));
        self.mem(IntMem::Ldrb, X6, X5, HDR_KIND);
        self.put(a::cmp_imm(W, X6, ObjKind::Native as u32, false));
        self.b_cond(Cond::Ne, miss);
        // The class version pins its MRO and every namespace and prototype view on it.
        self.ldr(X6, X5, HDR_TY);
        self.mem(IntMem::LdrW, X6, X6, TYPE_VERSION);
        self.imm(X16, u64::from(member.version));
        self.put(a::cmp(W, X6, X16, Shift::Lsl, 0));
        self.b_cond(Cond::Ne, miss);
        // The class's published instances are typed arrays.
        self.ldr(X8, X5, objects::native::Native::OPERATIONS_OFFSET as i64);
        self.cbz(false, X, X8, miss);
        let flags = if method { VIEW_PROTOTYPE } else { VIEW_PROTOTYPE | VIEW_LENGTH_TRACKING | VIEW_PENDING };
        self.mem(IntMem::Ldrb, X6, X5, i64::from(Field::JsTaFlags.offset()));
        self.imm(X16, u64::from(flags));
        self.put(a::tst(W, X6, X16, Shift::Lsl, 0));
        self.b_cond(Cond::Ne, miss);
        if let Some(field) = member.dict_field {
            // The instance `__dict__` past the payload (its operations table's content size).
            self.ldr(X8, X8, objects::native::Native::CONTENT_SIZE_OFFSET as i64);
            self.put(a::add_imm(AddSub::Add, X, X8, X8, 7, false));
            self.put(a::logical_imm(Logic::And, X, X8, X8, !7u64));
            self.put(a::add_shifted(AddSub::Add, X, X8, X5, X8, Shift::Lsl, 0));
            self.ldr(X6, X8, i64::from(field) * 8);
            self.imm(X16, UNBOUND);
        } else {
            self.ldr(X6, X5, i64::from(Field::JsTaExpandos.offset()));
            self.imm(X16, UNDEFINED);
        }
        self.put(a::cmp(X, X6, X16, Shift::Lsl, 0));
        self.b_cond(Cond::Ne, miss);
        if !member.prototype.is_none() {
            self.imm(X8, member.prototype.to_bits() & Value::PAYLOAD_MASK);
            self.mem(IntMem::LdrW, X6, X8, DICT_KEYS_VERSION);
            self.imm(X16, u64::from(member.keys));
            self.put(a::cmp(W, X6, X16, Shift::Lsl, 0));
            self.b_cond(Cond::Ne, miss);
            self.ldr(X6, X8, i64::from(Field::DictPrototype.offset()));
            self.imm(X16, member.parent.to_bits());
            self.put(a::cmp(X, X6, X16, Shift::Lsl, 0));
            self.b_cond(Cond::Ne, miss);
        }
        let Some(field) = member.field else {
            self.imm(X0, member.function.to_bits());
            self.str(X2, X3, 0);
            return;
        };
        // Inside its buffer (a detach empties it, a shrink may cut it off).
        self.ldr(X8, X5, i64::from(Field::JsTaCell.offset()));
        self.ldr(X6, X5, i64::from(Field::JsTaByteEnd.offset()));
        self.ldr(X7, X8, i64::from(Field::BackingByteLen.offset()));
        self.put(a::cmp(X, X6, X7, Shift::Lsl, 0));
        self.b_cond(Cond::Hi, miss);
        match field {
            MetadataField::Length => self.ldr(X0, X5, i64::from(Field::JsTaLength.offset())),
            MetadataField::ByteOffset => self.ldr(X0, X5, i64::from(Field::JsTaByteOffset.offset())),
            // A fixed view ends `length << shift` bytes past its offset.
            MetadataField::ByteLength => {
                self.ldr(X7, X5, i64::from(Field::JsTaByteOffset.offset()));
                self.put(a::add_shifted(AddSub::Sub, X, X0, X6, X7, Shift::Lsl, 0));
            }
        }
        self.box_native_int(X0);
    }

    /// The member of an instance of a JS class extending `Array` (the receiver in `x2`; the
    /// stub arguments are kept for `miss`) that the site's single `Plan::ArrayMember` way
    /// pins: `x0` = the member of the class views (a constant the class version pins), or
    /// the value in its `Array.prototype` slot under that dict's keys version (for a method,
    /// still the trained one), with the receiver or `NO_SELF` staged at `[x3]` (`method`).
    /// The receiver must keep no own property storage (the header flag clear); one that has
    /// some takes `miss`, whose leaf checks it.
    fn js_array_member(&mut self, member: vm::jit_api::js_cache::ArrayMemberHint, method: bool, miss: Label) {
        self.tag(X6, X2);
        self.cmp_tag(X6, HEAP_HI); // Kind::Obj exactly: a subclass instance, not an exact array.
        self.b_cond(Cond::Ne, miss);
        self.put(a::logical_imm(Logic::And, X, X5, X2, Value::PAYLOAD_MASK));
        // The class version pins its family (a list) and every prototype view on the walk.
        self.ldr(X6, X5, HDR_TY);
        self.mem(IntMem::LdrW, X6, X6, TYPE_VERSION);
        self.imm(X16, u64::from(member.version));
        self.put(a::cmp(W, X6, X16, Shift::Lsl, 0));
        self.b_cond(Cond::Ne, miss);
        self.mem(IntMem::LdrW, X6, X5, HDR_AUX);
        self.put(a::tst_imm(W, X6, u64::from(objects::list::JS_PROPERTIES)));
        self.b_cond(Cond::Ne, miss);
        if let Some(slot) = member.slot {
            self.imm(X8, slot.holder as u64);
            self.mem(IntMem::LdrW, X6, X8, DICT_KEYS_VERSION);
            self.imm(X16, u64::from(slot.keys));
            self.put(a::cmp(W, X6, X16, Shift::Lsl, 0));
            self.b_cond(Cond::Ne, miss);
            self.imm(X8, slot.slot as u64);
            self.ldr(X0, X8, 0);
            if method {
                // The receiver binding was decided for the trained member.
                self.imm(X16, member.value.to_bits());
                self.put(a::cmp(X, X0, X16, Shift::Lsl, 0));
                self.b_cond(Cond::Ne, miss);
            }
        } else {
            self.imm(X0, member.value.to_bits());
        }
        if method {
            if member.binds {
                self.str(X2, X3, 0);
            } else {
                self.imm(X7, NO_SELF);
                self.str(X7, X3, 0);
            }
        }
    }

    /// Single raw access to a fixed numeric view. Preserve all stub arguments on a miss.
    fn js_typed_number(&mut self, hint: vm::jit_api::js_cache::TypedIndex, store: bool, miss: Label) {
        use crate::ir::field::Field;
        use vm::js_runtime::buffers::{
            BackingCell, ElemKind, JsTypedArray, VIEW_LENGTH_TRACKING, VIEW_PENDING, VIEW_READONLY,
        };

        let float = matches!(hint.kind, ElemKind::F32 | ElemKind::F64);
        self.tag(X6, X2);
        self.tag(X7, X3);
        self.cmp_tag(X6, HEAP_HI); // Kind::Obj exactly, not the heap range.
        self.and_cmp_tag(X7, INT_HI);
        if store && !float {
            self.tag(X8, X4);
            self.and_cmp_tag(X8, INT_HI);
        }
        self.b_cond(Cond::Ne, miss);
        self.put(a::logical_imm(Logic::And, X, X5, X2, Value::PAYLOAD_MASK));
        self.mem(IntMem::Ldrb, X6, X5, HDR_KIND);
        self.put(a::cmp_imm(W, X6, ObjKind::Native as u32, false));
        self.b_cond(Cond::Ne, miss);
        self.ldr(X6, X5, objects::native::Native::OPERATIONS_OFFSET as i64);
        self.imm(X16, hint.operations as u64);
        self.put(a::cmp(X, X6, X16, Shift::Lsl, 0));
        self.b_cond(Cond::Ne, miss);
        self.mem(IntMem::Ldrb, X6, X5, JsTypedArray::KIND_OFFSET as i64);
        self.put(a::cmp_imm(W, X6, hint.kind as u32, false));
        self.b_cond(Cond::Ne, miss);

        self.mem(IntMem::Ldrb, X6, X5, i64::from(Field::JsTaFlags.offset()));
        let flags = VIEW_LENGTH_TRACKING | VIEW_PENDING;
        if store {
            self.put(a::tst_imm(W, X6, u64::from(flags | VIEW_READONLY)));
        } else {
            // Non-contiguous mask: not encodable as a logical immediate.
            self.imm(X16, u64::from(flags));
            self.put(a::tst(W, X6, X16, Shift::Lsl, 0));
        }
        self.b_cond(Cond::Ne, miss);
        self.ldr(X8, X5, i64::from(Field::JsTaCell.offset()));
        self.mem(IntMem::Ldrb, X6, X8, BackingCell::STATE_OFFSET as i64);
        self.put(a::cmp_imm(W, X6, u32::from(BackingCell::PRIVATE_STATE), false));
        self.b_cond(Cond::Ne, miss);
        self.ldr(X6, X5, i64::from(Field::JsTaByteEnd.offset()));
        self.ldr(X9, X8, i64::from(Field::BackingByteLen.offset()));
        self.put(a::cmp(X, X6, X9, Shift::Lsl, 0));
        self.b_cond(Cond::Hi, miss);
        self.sext(X6, X3);
        self.ldr(X9, X5, i64::from(Field::JsTaLength.offset()));
        self.put(a::cmp(X, X6, X9, Shift::Lsl, 0));
        self.b_cond(Cond::Hs, miss);

        self.ldr(X8, X8, i64::from(Field::BackingData.offset()));
        self.ldr(X9, X5, i64::from(Field::JsTaByteOffset.offset()));
        self.put(a::add_shifted(AddSub::Add, X, X8, X8, X9, Shift::Lsl, 0));
        let at = Addr::Index(X8, X6, IndexExt::Lsl, true);
        if float {
            let single = hint.kind == ElemKind::F32;
            let op = if store { a::FpMem::Str } else { a::FpMem::Ldr };
            if store {
                self.tag(X9, X4);
                self.load_double(X4, X9, D0, miss);
                if single { self.put(Ok(a::fcvt_s_from_d(D0, D0))); }
            }
            self.put(if single { a::ldst_fp_s(op, D0, at) } else { a::ldst_fp(op, D0, at) });
            if !store {
                if single { self.put(Ok(a::fcvt_d_from_s(D0, D0))); }
                self.box_double(X0, D0);
            }
            return;
        }

        let (load, write) = match hint.kind {
            ElemKind::I8 => (IntMem::LdrsbX, IntMem::Strb),
            ElemKind::U8 => (IntMem::Ldrb, IntMem::Strb),
            ElemKind::I16 => (IntMem::LdrshX, IntMem::Strh),
            ElemKind::U16 => (IntMem::Ldrh, IntMem::Strh),
            ElemKind::I32 => (IntMem::Ldrsw, IntMem::StrW),
            ElemKind::U32 => (IntMem::LdrW, IntMem::StrW),
            _ => unreachable!("unsupported TypedNumber kind"),
        };
        if store {
            self.put(a::ldst(write, X4, at));
        } else {
            self.put(a::ldst(load, X0, at));
            self.box_int(X0, X7);
        }
    }

    /// The own entry of the string `key` in the exact dict `object` with a literal's inline
    /// keys, found by identity as `dict::get_identical`: every entry of a literal of at most
    /// `IDENTITY_SCAN` keys, else entry `hint`. An inline dict has no property metadata, so
    /// the entry is a plain data property. Leaves the dict in `x5` and the entry's value
    /// offset (8 times its index) in `x6`; clobbers `x7` to `x10` and `x16`.
    fn js_literal_entry(&mut self, object: Gpr, key: Gpr, hint: u32, miss: Label) {
        use objects::dict::{IDENTITY_SCAN, MODE_DETACHED, MODE_INLINE};
        let (big, next, found) = (self.label(), self.label(), self.label());
        self.tag(X6, object);
        self.tag(X7, key);
        self.cmp_tag(X6, DICT_HI);
        self.and_cmp_tag(X7, STR_HI);
        self.b_cond(Cond::Ne, miss);
        self.put(a::logical_imm(Logic::And, X, X5, object, Value::PAYLOAD_MASK));
        self.mem(IntMem::Ldrb, X6, X5, DICT_MODE);
        self.imm(X16, u64::from(MODE_INLINE | MODE_DETACHED));
        self.put(a::logical_reg(Logic::And, W, X6, X6, X16, Shift::Lsl, 0));
        self.put(a::cmp_imm(W, X6, u32::from(MODE_INLINE), false));
        self.b_cond(Cond::Ne, miss);
        // The keys are the literal's frozen template's dense two-word entries.
        self.ldr(X8, X5, TABLE_BASE);
        self.put(a::logical_imm(Logic::And, X, X8, X8, Value::PAYLOAD_MASK));
        self.ldr(X9, X8, TABLE_BASE + TABLE_ENTRIES_LEN);
        self.ldr(X8, X8, DICT_ENTRIES);
        self.mov(X10, X8);
        self.put(a::cmp_imm(X, X9, IDENTITY_SCAN as u32, false));
        self.b_cond(Cond::Hi, big);
        // `x9`: the end of the entries.
        self.put(a::add_shifted(AddSub::Add, X, X9, X8, X9, Shift::Lsl, 4));
        self.put(a::cmp(X, X8, X9, Shift::Lsl, 0));
        self.b_cond(Cond::Hs, miss);
        self.bind(next);
        self.ldr(X7, X8, 0);
        self.put(a::cmp(X, X7, key, Shift::Lsl, 0));
        self.b_cond(Cond::Eq, found);
        self.put(a::add_imm(AddSub::Add, X, X8, X8, 16, false));
        self.put(a::cmp(X, X8, X9, Shift::Lsl, 0));
        self.b_cond(Cond::Lo, next);
        self.b(Target::Label(miss));
        self.bind(big);
        if hint <= 4095 {
            self.put(a::cmp_imm(X, X9, hint, false));
            self.b_cond(Cond::Ls, miss);
            self.add_const(X8, X8, i64::from(hint) * 16);
            self.ldr(X7, X8, 0);
            self.put(a::cmp(X, X7, key, Shift::Lsl, 0));
            self.b_cond(Cond::Eq, found);
        }
        self.b(Target::Label(miss));
        self.bind(found);
        self.put(a::add_shifted(AddSub::Sub, X, X6, X8, X10, Shift::Lsl, 0));
        self.put(a::shift_imm(Shift::Lsr, X, X6, X6, 1));
    }

    /// The probe of `dict::find_fast` for the string `key` (`x3`) with the cached hash `x4`
    /// in the compact, embedded string table of the dict `x5`, with a one-byte index: `found`
    /// at the identical key, `absent` at an empty bucket, `undecided` at a key of the same
    /// (or no cached) hash, which only a string comparison decides, and at any other table.
    /// Clobbers `x5` to `x11` and `x16`.
    fn js_str_probe(&mut self, found: Label, absent: Label, undecided: Label) {
        use objects::dict::{MODE_DETACHED, MODE_GENERAL, MODE_INLINE};
        let (probe, next) = (self.label(), self.label());
        self.mem(IntMem::Ldrb, X11, X5, DICT_MODE);
        self.imm(X16, u64::from(MODE_GENERAL | MODE_INLINE | MODE_DETACHED));
        self.put(a::logical_reg(Logic::And, W, X11, X11, X16, Shift::Lsl, 0));
        self.cbz(true, W, X11, undecided);
        self.ldr(X9, X5, DICT_SLOTS);
        self.put(a::add_imm(AddSub::Sub, X, X9, X9, 1, false));
        self.put(a::cmp_imm(X, X9, (DICT_BYTE_SLOTS - 1) as u32, false));
        self.b_cond(Cond::Hi, undecided);
        self.ldr(X10, X5, DICT_INDICES);
        self.ldr(X8, X5, DICT_ENTRIES);
        self.put(a::logical_reg(Logic::And, X, X6, X4, X9, Shift::Lsl, 0));
        self.mov(X7, X4);
        self.bind(probe);
        self.put(a::ldst(IntMem::Ldrb, X11, Addr::Index(X10, X6, IndexExt::Lsl, false)));
        self.put(a::cmp_imm(W, X11, DICT_BYTE_SENTINEL, false));
        self.b_cond(Cond::Eq, next);
        self.b_cond(Cond::Hi, absent);
        self.put(a::add_shifted(AddSub::Add, X, X11, X8, X11, Shift::Lsl, 4));
        self.ldr(X11, X11, 0);
        self.put(a::cmp(X, X11, X3, Shift::Lsl, 0));
        self.b_cond(Cond::Eq, found);
        self.put(a::logical_imm(Logic::And, X, X11, X11, Value::PAYLOAD_MASK));
        self.ldr(X11, X11, STR_HASH);
        self.put(a::cmp(X, X11, X4, Shift::Lsl, 0));
        self.b_cond(Cond::Eq, undecided);
        self.put(a::cmn_imm(X, X11, 1, false));
        self.b_cond(Cond::Eq, undecided);
        // `dict::Probe::advance`.
        self.bind(next);
        self.put(a::shift_imm(Shift::Lsr, X, X7, X7, 5));
        self.put(a::add_shifted(AddSub::Add, X, X6, X6, X6, Shift::Lsl, 2));
        self.put(a::add_shifted(AddSub::Add, X, X6, X6, X7, Shift::Lsl, 0));
        self.put(a::add_imm(AddSub::Add, X, X6, X6, 1, false));
        self.put(a::logical_reg(Logic::And, X, X6, X6, X9, Shift::Lsl, 0));
        self.b(Target::Label(probe));
    }

    /// Branch to the interpreter's precise writer only when this store needs its barrier.
    fn guard_element_store(&mut self, owner: Gpr, value: Gpr, slow: Label) {
        let store = self.label();
        self.mem(IntMem::Ldrb, X9, owner, HDR_GC);
        self.tbz(false, X9, 0, store);
        self.imm(X16, Value::HEAP_MIN);
        self.put(a::cmp(X, value, X16, Shift::Lsl, 0));
        self.b_cond(Cond::Hs, slow);
        self.bind(store);
    }

    /// A dirty indexed slot is already covered even while its owner is watched.
    fn guard_indexed_store(&mut self, owner: Gpr, value: Gpr, index: Gpr, slow: Label) {
        use gc::Heap;

        let store = self.label();
        self.mem(IntMem::Ldrb, X9, owner, HDR_GC);
        self.tbz(false, X9, 0, store);
        self.imm(X16, Value::HEAP_MIN);
        self.put(a::cmp(X, value, X16, Shift::Lsl, 0));
        self.b_cond(Cond::Lo, store);
        self.put(a::shift_imm(Shift::Lsr, X, X9, index, Heap::CARD_INDEX_LIMIT.trailing_zeros()));
        self.cbz(true, X, X9, slow);
        self.ldr(X16, SHARED, SHARED_CARD_CACHE);
        self.ldr(X16, X16, 0);
        self.cbz(false, X, X16, slow);
        self.put(a::shift_imm(Shift::Lsr, X, X9, owner, 4));
        self.put(a::add_shifted(AddSub::Add, X, X9, X9, index, Shift::Lsr, Heap::CARD_SHIFT as u32));
        self.put(a::logical_imm(Logic::And, X, X9, X9, Heap::CARD_CACHE_MASK as u64));
        self.put(a::ldst(IntMem::LdrX, X9, Addr::Index(X16, X9, IndexExt::Lsl, true)));
        self.put(a::shift_imm(Shift::Lsl, X, X16, owner, Heap::CARD_OWNER_SHIFT));
        self.put(a::logical_reg(Logic::Orr, X, X16, X16, index, Shift::Lsr, Heap::CARD_SHIFT as u32));
        self.put(a::cmp(X, X9, X16, Shift::Lsl, 0));
        self.b_cond(Cond::Ne, slow);
        self.bind(store);
    }

    const fn new() -> Self {
        Self {
            hot: Vec::new(),
            cold: Vec::new(),
            section: Section::Hot,
            labels: Vec::new(),
            fixups: Vec::new(),
            far: Vec::new(),
            pool: Vec::new(),
            ok: true,
            long_tests: false,
        }
    }

    /// An assembler sized for a function of `words` bytecode words: the templates average
    /// below these many machine words, labels and branches per bytecode word.
    /// The buffers come from the thread's [`SCRATCH`].
    fn for_words(words: usize) -> Self {
        let Scratch { mut hot, mut cold, mut labels, mut fixups } = SCRATCH.take();
        hot.reserve(8 * words + 64);
        cold.reserve(8 * words + 64);
        labels.reserve(4 * words + 16);
        fixups.reserve(4 * words + 16);
        Self {
            hot,
            cold,
            section: Section::Hot,
            labels,
            fixups,
            far: Vec::with_capacity(words + 16),
            pool: Vec::new(),
            ok: true,
            long_tests: false,
        }
    }

    const fn words(&mut self) -> &mut Vec<u32> {
        match self.section {
            Section::Hot => &mut self.hot,
            Section::Cold => &mut self.cold,
        }
    }

    fn label(&mut self) -> Label {
        self.labels.push(UNBOUND_LABEL);
        Label(self.labels.len() - 1)
    }

    fn bind(&mut self, label: Label) {
        let at = self.words().len() as u32;
        self.labels[label.0] = match self.section {
            Section::Hot => at,
            Section::Cold => at | COLD_LABEL,
        };
    }

    /// Appends one instruction; an encoding error fails the whole compilation.
    fn put(&mut self, word: Result<u32, EmitError>) {
        if let Ok(word) = word {
            self.words().push(word);
        } else {
            cold_path();
            self.ok = false;
            self.words().push(a::brk(0));
        }
    }

    /// Appends a branch encoded with offset 0 and records its target.
    fn branch(&mut self, word: Result<u32, EmitError>, target: Target) {
        let at = (self.section, self.words().len());
        self.put(word);
        match target {
            Target::Label(label) => self.fixup(at, Fixup::Label(label)),
            Target::Far(far) => self.far.push((
                match at.0 {
                    Section::Hot => at.1,
                    Section::Cold => at.1 | COLD_FAR,
                },
                far,
            )),
        }
    }

    /// Records that the instruction at `at` refers to `target`.
    fn fixup(&mut self, at: (Section, usize), target: Fixup) {
        // Code and labels are far below 2^31 words (the area is at most `MAX_AREA` bytes).
        let index = at.1 as u32;
        let at = match at.0 {
            Section::Hot => index,
            Section::Cold => index | COLD_LABEL,
        };
        self.fixups.push((at, target.pack()));
    }

    /// The fixups from the `first`: each instruction's section, word there and target.
    fn fixups_from(&self, first: usize) -> impl Iterator<Item = (Section, usize, Fixup)> + '_ {
        self.fixups[first..].iter().map(|&(at, target)| {
            let section = if at & COLD_LABEL != 0 { Section::Cold } else { Section::Hot };
            (section, (at & !COLD_LABEL) as usize, Fixup::unpack(target))
        })
    }

    fn b(&mut self, target: Target) {
        self.branch(a::b(0), target);
    }

    /// Branches to a runtime stub that usually continues elsewhere (a transfer into other
    /// baseline code, an exit) and else returns through `x30` to the instruction after
    /// this pair. Not a `bl`: each `bl` whose stub leaves by branching strands an entry on
    /// the return-address predictor's stack, and every `ret` below it then mispredicts:
    /// the trampoline's return to Rust and each Rust frame above it.
    fn branch_linked(&mut self, far: Far) {
        self.put(a::adr(Gpr::LR, 8));
        self.b(Target::Far(far));
    }

    fn b_cond(&mut self, cond: Cond, label: Label) {
        self.branch(a::b_cond(cond, 0), Target::Label(label));
    }

    fn cbz(&mut self, nonzero: bool, w: Width, rt: Gpr, label: Label) {
        self.branch(a::cbz(nonzero, w, rt, 0), Target::Label(label));
    }

    fn tbz(&mut self, nonzero: bool, rt: Gpr, bit: u32, label: Label) {
        if self.long_tests {
            // The inverse test skips a `b`, which reaches ±128 MiB; the flags stay as they were.
            self.put(a::tbz(!nonzero, rt, bit, 8));
            self.b(Target::Label(label));
        } else {
            self.branch(a::tbz(nonzero, rt, bit, 0), Target::Label(label));
        }
    }

    /// Loads or stores through `[base, #offset]`, or through `x17` as an index when the
    /// offset has no immediate form (`rt` and `base` must not be `x17` then).
    fn mem(&mut self, op: IntMem, rt: Gpr, base: Gpr, offset: i64) {
        let size = i64::from(op.size());
        let scaled = offset >= 0 && offset % size == 0 && offset / size <= 4095;
        if scaled || (-256..=255).contains(&offset) {
            self.put(a::ldst(op, rt, Addr::offset(base, offset, op.size())));
        } else {
            self.imm(X17, offset as u64);
            self.put(a::ldst(
                op,
                rt,
                Addr::Index(base, X17, IndexExt::Lsl, false),
            ));
        }
    }

    fn ldr(&mut self, rt: Gpr, base: Gpr, offset: i64) {
        self.mem(IntMem::LdrX, rt, base, offset);
    }

    fn str(&mut self, rt: Gpr, base: Gpr, offset: i64) {
        self.mem(IntMem::StrX, rt, base, offset);
    }

    fn mov(&mut self, rd: Gpr, rn: Gpr) {
        self.put(a::mov(X, rd, rn));
    }

    /// Sign-extends the low 47 payload bits, ignoring the tag.
    fn sext(&mut self, rd: Gpr, rn: Gpr) {
        self.put(a::bitfield_alias(BitfieldAlias::Sbfx, X, rd, rn, 0, 47));
    }

    /// All 47 payload bits of a known immediate int convert to double exactly.
    fn int_to_double(&mut self, value: Gpr, double: Fpr) {
        self.sext(X17, value);
        self.put(a::int_to_fp(true, X, double, X17, 0));
    }

    /// Converts a float or immediate int with the sign-extended high field `tag`; else `slow`.
    fn load_double(&mut self, value: Gpr, tag: Gpr, double: Fpr, slow: Label) {
        let int = self.label();
        let done = self.label();
        self.cmp_tag(tag, INT_HI);
        self.b_cond(Cond::Eq, int);
        self.b_cond(Cond::Hi, slow);
        self.put(a::fmov_from_gpr(double, value));
        self.b(Target::Label(done));
        self.bind(int);
        self.int_to_double(value, double);
        self.bind(done);
    }

    /// `Value::from_f64`: canonicalize untrusted NaN payloads, preserving their sign.
    fn box_double(&mut self, dest: Gpr, double: Fpr) {
        self.put(a::fmov_to_gpr(dest, double));
        self.put(a::logical_imm(Logic::And, X, X17, dest, 1 << 63));
        self.put(a::logical_imm(Logic::Orr, X, X17, X17, Value::CANON_NAN));
        self.put(Ok(a::fcmp(false, double, Some(double))));
        self.put(a::cond_select(CondSel::Csel, X, dest, dest, X17, Cond::Vc));
    }

    /// Extracts the high 17 bits, sign-extended so a boxed tag is a small negative.
    fn tag(&mut self, rd: Gpr, value: Gpr) {
        self.put(a::shift_imm(Shift::Asr, X, rd, value, 47));
    }

    /// Sign extension preserves unsigned ordering among the 17-bit fields. Adding the
    /// negated expected tag therefore gives the original unsigned comparison's C and Z.
    fn cmp_tag(&mut self, tag: Gpr, hi: u64) {
        self.put(a::cmn_imm(X, tag, tag_distance(hi), false));
    }

    /// Keep Z set only if the previous comparison matched and this tag also matches.
    fn and_cmp_tag(&mut self, tag: Gpr, hi: u64) {
        self.put(a::ccmp(true, X, tag, CcmpOperand::Imm(tag_distance(hi)), 0, Cond::Eq));
    }

    /// Boxes a shifted payload using the tag register of an already-guarded int.
    fn box_shifted(&mut self, rd: Gpr, tag: Gpr) {
        self.put(a::extr(X, rd, tag, rd, 17));
    }

    /// Replaces bits 47..63 of an unshifted payload with an already-guarded int's tag.
    fn box_int(&mut self, rd: Gpr, tag: Gpr) {
        self.put(a::bitfield_alias(BitfieldAlias::Bfi, X, rd, tag, 47, 17));
    }

    /// A native result has no guarded input tag to reuse. Only the low 17 bits of the
    /// tag source matter to BFI, so its sign-extended form fits a single MOVN.
    fn box_native_int(&mut self, rd: Gpr) {
        self.put(a::move_wide(MoveWide::Movn, X, X16, (!INT_HI) as u16, 0));
        self.box_int(rd, X16);
    }

    /// Extracts an inline slot count from `Instance`'s packed aux word.
    fn slot_count(&mut self, rd: Gpr, aux: Gpr, shift: u32) {
        self.put(a::bitfield_alias(BitfieldAlias::Ubfx, W, rd, aux, shift, 8));
    }

    /// `rd = value`: a `movz`/`movn`/`movk` sequence of at most two instructions, else one
    /// literal load from the constant pool after the code.
    fn imm(&mut self, rd: Gpr, value: u64) {
        match imm_sequence(rd, value) {
            Ok((words, len)) if len <= 2 => {
                let out = self.words();
                out.push(words[0]);
                if len == 2 {
                    out.push(words[1]);
                }
            }
            Ok(_) => {
                let index = if let Some(index) = self.pool.iter().position(|&entry| entry == value)
                {
                    index
                } else {
                    self.pool.push(value);
                    self.pool.len() - 1
                };
                let at = (self.section, self.words().len());
                self.put(a::ldr_literal(a::Literal::X, rd, 0));
                self.fixup(at, Fixup::Pool(index));
            }
            Err(error) => self.put(Err(error)),
        }
    }

    /// `rd = value` in one instruction: a single `movz`/`movn`/`orr`, else a literal load
    /// from the constant pool (for constants used once per execution).
    fn imm_one(&mut self, rd: Gpr, value: u64) {
        if imm_sequence(rd, value).is_ok_and(|(_, len)| len == 1) {
            self.imm(rd, value);
            return;
        }
        let index = if let Some(index) = self.pool.iter().position(|&entry| entry == value) {
            index
        } else {
            self.pool.push(value);
            self.pool.len() - 1
        };
        let at = (self.section, self.words().len());
        self.put(a::ldr_literal(a::Literal::X, rd, 0));
        self.fixup(at, Fixup::Pool(index));
    }

    /// `rd` = the double with `bits`, one literal load from the constant pool.
    fn ldr_double(&mut self, rd: Fpr, bits: u64) {
        let index = if let Some(index) = self.pool.iter().position(|&entry| entry == bits) {
            index
        } else {
            self.pool.push(bits);
            self.pool.len() - 1
        };
        let at = (self.section, self.words().len());
        self.put(a::ldr_literal_fp(rd, 0));
        self.fixup(at, Fixup::Pool(index));
    }

    /// `rd = rn + value` for `value` below 2^24 in magnitude.
    fn add_const(&mut self, rd: Gpr, rn: Gpr, value: i64) {
        let (op, magnitude) = if value < 0 {
            (AddSub::Sub, value.unsigned_abs())
        } else {
            (AddSub::Add, value.unsigned_abs())
        };
        if magnitude >= 1 << 24 {
            self.put(Err(EmitError::Immediate));
            return;
        }
        let (high, low) = ((magnitude >> 12) as u32, (magnitude & 0xfff) as u32);
        if high == 0 {
            self.put(a::add_imm(op, X, rd, rn, low, false));
        } else {
            self.put(a::add_imm(op, X, rd, rn, high, true));
            if low != 0 {
                self.put(a::add_imm(op, X, rd, rd, low, false));
            }
        }
    }

    /// `w16 += delta` on the 32-bit word at `[base, #offset]`.
    fn bump(&mut self, base: Gpr, offset: i64, delta: i32) {
        let op = if delta < 0 { AddSub::Sub } else { AddSub::Add };
        self.mem(IntMem::LdrW, X16, base, offset);
        self.put(a::add_imm(op, W, X16, X16, delta.unsigned_abs(), false));
        self.mem(IntMem::StrW, X16, base, offset);
    }

    /// The code: both sections, labels resolved; with the label positions (in words) and the
    /// runtime branches (in bytes), and the bytes before the constant pool.
    fn finish(self) -> Option<Finished> {
        self.finish_checked().ok()
    }

    /// [`Self::finish`], saying why it made no code.
    fn finish_checked(mut self) -> Result<Finished, Unfinished> {
        let hot_len = self.hot.len();
        let code = hot_len + self.cold.len();
        // The constant pool, 8-byte aligned (`brk` padding).
        let pool = code + code % 2;
        // Label positions in words (unbound ones stay `UNBOUND_LABEL`).
        let hot_words = u32::try_from(hot_len).map_err(|_| Unfinished::Other)?;
        for label in &mut self.labels {
            if *label != UNBOUND_LABEL && *label & COLD_LABEL != 0 {
                *label = (*label & !COLD_LABEL).checked_add(hot_words).ok_or(Unfinished::Other)?;
            }
        }
        for (at, _) in &mut self.far {
            *at = if *at & COLD_FAR != 0 { hot_len + (*at & !COLD_FAR) } else { *at } * 4;
        }
        // One stream: the cold section after the hot one.
        let cold = core::mem::take(&mut self.cold);
        let mut words = core::mem::take(&mut self.hot);
        words.extend_from_slice(&cold);
        for &(at, target) in &self.fixups {
            let at = if at & COLD_LABEL != 0 { (at & !COLD_LABEL) + hot_words } else { at } as usize;
            let word = &mut words[at];
            if target & Fixup::POOL == 0 {
                let to = self.labels[target as usize];
                if to == UNBOUND_LABEL {
                    return Err(Unfinished::Other);
                }
                let offset = (i64::from(to) - at as i64) * 4;
                *word = a::with_branch_offset(*word, offset).map_err(|_| {
                    // `tbz`/`tbnz` (bits 25..31 `x011011`) reach ±32 KiB only.
                    if *word & 0x7e00_0000 == 0x3600_0000 { Unfinished::TestRange } else { Unfinished::Other }
                })?;
            } else {
                // `ldr xt, literal`: imm19 words at bits 5..24, within ±1 MiB.
                let index = (target & !Fixup::POOL) as usize;
                let offset = (pool + index * 2) as i64 - at as i64;
                if !(-(1 << 18)..1 << 18).contains(&offset) {
                    return Err(Unfinished::Other);
                }
                *word = *word & !(0x7_ffff << 5) | ((offset as u32 & 0x7_ffff) << 5);
            }
        }
        if !self.ok {
            return Err(Unfinished::Other);
        }
        for position in &mut self.labels {
            if *position == UNBOUND_LABEL {
                *position = 0;
            }
        }
        if code % 2 != 0 {
            words.push(a::brk(0));
        }
        let mut bytes = Vec::with_capacity(4 * pool + 8 * self.pool.len());
        bytes.extend_from_slice(le_bytes(&words));
        bytes.extend_from_slice(le_bytes(&self.pool));
        Scratch::keep(Scratch {
            hot: words,
            cold,
            labels: Vec::new(),
            fixups: self.fixups,
        });
        Ok((bytes, self.labels, self.far, pool * 4))
    }
}

/// An integer of the code's encoding: no padding, so any byte of it may be read.
trait Word: Copy {}
impl Word for u32 {}
impl Word for u64 {}

/// The little-endian bytes of `values` (the instruction stream's and the pool's encoding).
const fn le_bytes<T: Word>(values: &[T]) -> &[u8] {
    const { assert!(cfg!(target_endian = "little")) };
    // SAFETY: a `Word` has no padding; the bytes live as long as `values`.
    unsafe { core::slice::from_raw_parts(values.as_ptr().cast::<u8>(), size_of_val(values)) }
}

/// Points the branch at byte `offset` of `code` (which will run at `at`) to `target`.
pub fn link(code: &mut [u8], offset: usize, at: usize, target: usize) -> bool {
    let Some(bytes) = code.get(offset..offset + 4) else {
        return false;
    };
    let word = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let Ok(word) = a::with_branch_offset(word, target as i64 - at as i64) else {
        return false;
    };
    code[offset..offset + 4].copy_from_slice(&word.to_le_bytes());
    true
}

/// The runtime stubs of an area (design §4.2, §4.3, §8.3), for the tier whose shared block is
/// at `shared`.
pub fn runtime(shared: *const Shared) -> Option<(Vec<u8>, RuntimeOffsets)> {
    // SAFETY: the tier passes its live shared block.
    let counting = unsafe { (*shared).count_transitions };
    let count = |asm: &mut Asm, offset: i64| {
        if counting {
            asm.ldr(X16, SHARED, offset);
            asm.put(a::add_imm(AddSub::Add, X, X16, X16, 1, false));
            asm.str(X16, SHARED, offset);
        }
    };
    let mut asm = Asm::new();
    let [
        direct,
        decline,
        trampoline,
        exit_continue,
        tramp_continue,
        tramp_return,
        exit_word,
        transfer,
        leave,
        leave_other,
        leave_word,
        step_stub,
        service_stub,
        trace_stub,
        recompile_stub,
        sample_stub,
        traced,
        traced_not,
        run,
        run_header,
        run_canonical,
        run_common,
    ] = core::array::from_fn(|_| asm.label());

    // The direct entry: handler registers, `x20` = the claimed slot, lr = the driver's.
    asm.bind(direct);
    asm.ldr(SHARED, HPC, SLOT_RUNNING);
    activation_frame(&mut asm);
    asm.bump(SHARED, SHARED_RUNNING, 1);
    count(&mut asm, SHARED_ENTRIES);
    asm.mem(IntMem::Ldrb, X16, TH, ALLOWED);
    asm.cbz(false, W, X16, decline);
    asm.ldr(X16, HPC, SLOT_MCODE);
    asm.put(a::branch_reg(BranchReg::Br, X16));
    // Not now (a mode switched while the anchor was claimed): `claim` did `ENTER`'s work, so
    // the interpreter continues after it.
    asm.bind(decline);
    asm.ldr(X0, HPC, SLOT_PC);
    asm.put(a::add_imm(AddSub::Add, X, X0, X0, 4, false));
    asm.b(Target::Label(exit_continue));

    // The trampoline: `EnterFn` (th, base, mcode, kbase), C ABI.
    asm.bind(trampoline);
    asm.put(a::ldst_pair(
        PairOp::StpX,
        Gpr::FP,
        Gpr::LR,
        PairAddr::Pre(Gpr::SP, -96),
    ));
    asm.mov(Gpr::FP, Gpr::SP);
    for (index, pair) in SAVED_PAIRS.iter().enumerate() {
        let offset = 16 + 16 * index as i64;
        let (first, second) = (reg(pair.0), reg(pair.1));
        asm.put(a::ldst_pair(
            PairOp::StpX,
            first,
            second,
            PairAddr::Offset(Gpr::SP, offset),
        ));
    }
    asm.imm(SHARED, shared.addr() as u64);
    asm.mov(TH, X0);
    asm.mov(BASE, X1);
    asm.mov(KBASE, X3);
    asm.mov(TABLE, Gpr::ZR);
    activation_frame(&mut asm);
    asm.bump(SHARED, SHARED_RUNNING, 1);
    count(&mut asm, SHARED_ENTRIES);
    asm.put(a::branch_reg(BranchReg::Br, X2));

    // Continue in the interpreter at `x0` in the frame at BASE.
    asm.bind(exit_continue);
    asm.str(X0, TH, TH_PC);
    asm.str(BASE, TH, TH_BASE);
    asm.bump(SHARED, SHARED_RUNNING, -1);
    count(&mut asm, SHARED_EXITS);
    asm.cbz(false, X, TABLE, tramp_continue);
    asm.ldr(X16, BASE, FUNC);
    asm.put(a::logical_imm(Logic::And, X, X16, X16, Value::PAYLOAD_MASK));
    asm.ldr(KBASE, X16, FUNC_KBASE);
    asm.mov(HPC, X0);
    asm.put(a::ldst(IntMem::LdrW, INS, Addr::Post(HPC, 4)));
    asm.put(a::logical_imm(Logic::And, W, X16, INS, 0xff));
    asm.put(a::ldst(
        IntMem::LdrX,
        X16,
        Addr::Index(TABLE, X16, IndexExt::Lsl, true),
    ));
    pop_activation(&mut asm);
    asm.put(a::branch_reg(BranchReg::Br, X16));
    asm.bind(tramp_continue);
    asm.put(a::move_wide(MoveWide::Movn, X, X0, 0, 0));
    asm.bind(tramp_return);
    asm.put(a::add_imm(
        AddSub::Add,
        X,
        Gpr::SP,
        Gpr::SP,
        ACTIVATION as u32,
        false,
    ));
    for (index, pair) in SAVED_PAIRS.iter().enumerate() {
        let offset = 16 + 16 * index as i64;
        let (first, second) = (reg(pair.0), reg(pair.1));
        asm.put(a::ldst_pair(
            PairOp::LdpX,
            first,
            second,
            PairAddr::Offset(Gpr::SP, offset),
        ));
    }
    asm.put(a::ldst_pair(
        PairOp::LdpX,
        Gpr::FP,
        Gpr::LR,
        PairAddr::Post(Gpr::SP, 96),
    ));
    asm.put(a::branch_reg(BranchReg::Ret, Gpr::LR));

    // Leave the driver with the word in `x0` (published boundary).
    asm.bind(exit_word);
    asm.bump(SHARED, SHARED_RUNNING, -1);
    count(&mut asm, SHARED_EXITS);
    asm.cbz(false, X, TABLE, tramp_return);
    asm.mov(HPC, X0);
    pop_activation(&mut asm);
    asm.imm(X16, (vm::jit_api::jit_resume as *const () as usize) as u64);
    asm.put(a::branch_reg(BranchReg::Br, X16));

    // Move to the code of `x0` in the frame at BASE.
    asm.bind(transfer);
    asm.ldr(X16, BASE, FUNC);
    asm.put(a::logical_imm(Logic::And, X, X16, X16, Value::PAYLOAD_MASK));
    asm.ldr(KBASE, X16, FUNC_KBASE);
    asm.mem(IntMem::Ldrb, X16, TH, ALLOWED);
    asm.cbz(false, W, X16, exit_continue);
    // A generator YIELD/ITER_NEXT or SEND can resume *another* frame directly
    // at its loop header. This is a trace back edge too, not a plain map lookup.
    let (mapped, run_trace) = (asm.label(), asm.label());
    // SAFETY: the tier's shared block outlives its runtime stubs.
    if unsafe { (*shared).traces } {
        asm.mem(IntMem::Ldrb, X17, X0, 0);
        asm.put(a::cmp_imm(W, X17, u32::from(vm::jit_api::JLOOP), false));
        asm.b_cond(Cond::Eq, run_trace);
        // The threaded anchor counts an armed continuation or enters its installed
        // trace directly. A floor-only JBASE still takes the ordinary map lookup.
        asm.put(a::cmp_imm(W, X17, u32::from(vm::jit_api::JSTITCH), false));
        asm.b_cond(Cond::Eq, exit_continue);
    }
    asm.ldr(X16, KBASE, K_BASELINE);
    asm.cbz(false, X, X16, traced);
    asm.bind(mapped);
    asm.put(a::ldst_pair(
        PairOp::LdpX,
        X17,
        X9,
        PairAddr::Offset(X16, record_offsets::WORDS as i64),
    ));
    asm.put(a::add_shifted(AddSub::Sub, X, X17, X0, X17, Shift::Lsl, 0));
    asm.put(a::cmp(X, X17, X9, Shift::Lsl, 0));
    asm.b_cond(Cond::Hs, exit_continue);
    asm.ldr(X9, X16, record_offsets::MAP as i64);
    asm.put(a::ldst(
        IntMem::LdrW,
        X9,
        Addr::Index(X9, X17, IndexExt::Lsl, false),
    ));
    asm.cbz(false, W, X9, exit_continue);
    asm.ldr(X16, X16, record_offsets::START as i64);
    asm.put(a::add_shifted(AddSub::Add, X, X16, X16, X9, Shift::Lsl, 0));
    asm.put(a::branch_reg(BranchReg::Br, X16));
    // Code without machine code of this tier at a function-entry trace's anchor (a callee
    // entered from a template or a generic step): the trace runs from here, so its return
    // comes back through the transfer instead of the interpreter and a re-entry anchor. An
    // exit at the anchor itself continues in the interpreter, as it would there.
    asm.bind(traced);
    asm.mem(IntMem::Ldrb, X17, X0, 0);
    asm.put(a::cmp_imm(W, X17, u32::from(vm::jit_api::JENTER), false));
    asm.b_cond(Cond::Ne, exit_continue);
    asm.bind(run_trace);
    asm.str(X0, Gpr::FP, F_PC);
    asm.mov(X2, X0);
    asm.mov(X0, SHARED);
    asm.mov(X1, TH);
    asm.mov(X3, BASE);
    asm.mov(X4, KBASE);
    asm.mov(X5, Gpr::ZR);
    let trace_entry: TraceFn = enter_trace;
    asm.imm(X16, (trace_entry as usize) as u64);
    asm.put(a::branch_reg(BranchReg::Blr, X16));
    asm.cbz(false, X, X0, traced_not);
    asm.put(a::cmp_imm(X, X0, STEP_TRANSFER as u32, false));
    asm.b_cond(Cond::Ne, leave);
    asm.ldr(X16, TH, TH_PC);
    asm.ldr(X17, Gpr::FP, F_PC);
    asm.put(a::cmp(X, X16, X17, Shift::Lsl, 0));
    asm.b_cond(Cond::Ne, leave);
    asm.ldr(X0, TH, TH_PC);
    asm.ldr(BASE, TH, TH_BASE);
    asm.b(Target::Label(exit_continue));
    asm.bind(traced_not);
    asm.ldr(X0, Gpr::FP, F_PC);
    // A declined/no-progress trace leaves the frame intact. Execute its header
    // once in the current floor, without retrying the very same trace.
    asm.ldr(X16, KBASE, K_BASELINE);
    asm.cbz(true, X, X16, mapped);
    asm.b(Target::Label(exit_continue));

    // A generic run (`bl` from a function's code): x20 = the first word's `pc` past its core
    // word, x17 = the run's stop word. The handler gets the interpreter's registers (`ins` in
    // w25, the stop as its table in x23); the tier's registers come back from the activation
    // frame; the handler's status returns in x0. `run_header` takes the canonical word in w9
    // for a word that may carry an anchor byte (a loop header, the entry, a call's return
    // address).
    // Under an anchor byte the word runs with the byte the anchor saved NOW
    // ([`anchored_byte`]): a site requickened since compilation runs its current plan's
    // handler (a handler trusts its site record to be of its own form), and none saved runs
    // the canonical word.
    let canonical = asm.label();
    asm.bind(run_canonical);
    asm.mem(IntMem::LdrW, INS, HPC, -4);
    asm.put(a::logical_imm(Logic::And, W, X16, INS, 0xff));
    asm.put(a::add_imm(
        AddSub::Sub,
        W,
        X16,
        X16,
        u32::from(vm::jit_api::JLOOP),
        false,
    ));
    asm.put(a::cmp_imm(
        W,
        X16,
        u32::from(vm::jit_api::JBASE - vm::jit_api::JLOOP),
        false,
    ));
    asm.put(a::cond_select(a::CondSel::Csel, W, INS, X9, INS, Cond::Ls));
    asm.b(Target::Label(run_common));
    asm.bind(run_header);
    asm.mem(IntMem::LdrW, INS, HPC, -4);
    asm.put(a::logical_imm(Logic::And, W, X16, INS, 0xff));
    let jloop = u32::from(vm::jit_api::JLOOP);
    asm.put(a::add_imm(AddSub::Sub, W, X16, X16, jloop, false));
    let span = u32::from(vm::jit_api::JBASE - vm::jit_api::JLOOP);
    asm.put(a::cmp_imm(W, X16, span, false));
    asm.b_cond(Cond::Hi, run_common);
    asm.str(Gpr::LR, Gpr::FP, F_LR);
    asm.str(X17, Gpr::FP, F_PC);
    asm.str(X9, Gpr::FP, F_CANON);
    asm.mov(X0, TH);
    asm.put(a::add_imm(AddSub::Sub, X, X1, HPC, 4, false));
    let saved: unsafe extern "C" fn(*mut Thread, *const Ins) -> u64 = anchored_byte;
    asm.imm(X16, (saved as usize) as u64);
    asm.put(a::branch_reg(BranchReg::Blr, X16));
    asm.ldr(X9, Gpr::FP, F_CANON);
    asm.ldr(X17, Gpr::FP, F_PC);
    asm.ldr(Gpr::LR, Gpr::FP, F_LR);
    asm.put(a::cmp_imm(X, X0, 0xff, false));
    asm.b_cond(Cond::Hi, canonical);
    asm.put(a::logical_imm(Logic::And, W, X9, X9, 0xffff_ff00));
    asm.put(a::logical_reg(Logic::Orr, W, X9, X9, X0, Shift::Lsl, 0));
    asm.bind(canonical);
    asm.mov(INS, X9);
    asm.b(Target::Label(run_common));
    asm.bind(run);
    asm.mem(IntMem::LdrW, INS, HPC, -4);
    asm.bind(run_common);
    asm.str(Gpr::LR, Gpr::FP, F_LR);
    asm.put(a::logical_imm(Logic::And, W, X16, INS, 0xff));
    asm.put(a::ldst(
        IntMem::LdrX,
        X16,
        Addr::Index(QUICK, X16, IndexExt::Lsl, true),
    ));
    asm.mov(TABLE, X17);
    asm.put(a::ldst_pair(
        PairOp::StpX,
        BASE,
        KBASE,
        PairAddr::Offset(Gpr::FP, F_BASE),
    ));
    asm.put(a::branch_reg(BranchReg::Blr, X16));
    asm.put(a::ldst_pair(
        PairOp::LdpX,
        SHARED,
        TABLE,
        PairAddr::Offset(Gpr::FP, F_SHARED),
    ));
    asm.put(a::ldst_pair(
        PairOp::LdpX,
        TH,
        QUICK,
        PairAddr::Offset(Gpr::FP, F_TH),
    ));
    asm.put(a::ldst_pair(
        PairOp::LdpX,
        BASE,
        KBASE,
        PairAddr::Offset(Gpr::FP, F_BASE),
    ));
    asm.ldr(INTERP, Gpr::FP, F_INTERP);
    // Only a run that reached its stop returns to its site. All other outcomes
    // leave through the same runtime targets regardless of the calling function.
    let stopped = asm.label();
    asm.put(a::cmn_imm(X, X0, RUN_STOP_NEG, false));
    asm.b_cond(Cond::Eq, stopped);
    asm.put(a::cmn_imm(X, X0, 1, false));
    asm.b_cond(Cond::Ne, exit_word);
    asm.put(a::ldst_pair(PairOp::LdpX, X0, BASE, PairAddr::Offset(TH, TH_PC)));
    asm.b(Target::Label(transfer));
    asm.bind(stopped);
    asm.ldr(Gpr::LR, Gpr::FP, F_LR);
    asm.put(a::branch_reg(BranchReg::Ret, Gpr::LR));

    // After a generic step that did not fall through: `x0` is its status.
    asm.bind(leave);
    asm.put(a::cmp_imm(X, X0, STEP_TRANSFER as u32, false));
    asm.b_cond(Cond::Ne, leave_other);
    asm.ldr(X0, TH, TH_PC);
    asm.ldr(BASE, TH, TH_BASE);
    asm.b(Target::Label(transfer));
    asm.bind(leave_other);
    asm.put(a::cmp_imm(X, X0, STEP_INTERPRET as u32, false));
    asm.b_cond(Cond::Ne, leave_word);
    asm.ldr(X0, TH, TH_PC);
    asm.ldr(BASE, TH, TH_BASE);
    asm.b(Target::Label(exit_continue));
    asm.bind(leave_word);
    asm.ldr(X0, TH, TH_WORD);
    asm.b(Target::Label(exit_word));

    // The generic step's Rust half (called with `bl`, so lr returns into the function).
    asm.bind(step_stub);
    let step_fn: HelperFn = step;
    asm.imm(X16, (step_fn as usize) as u64);
    asm.put(a::branch_reg(BranchReg::Br, X16));

    // The back-edge safepoint's Rust half, likewise.
    asm.bind(service_stub);
    let service_fn: HelperFn = service;
    asm.imm(X16, (service_fn as usize) as u64);
    asm.put(a::branch_reg(BranchReg::Br, X16));

    // The recompilation's Rust half, likewise.
    asm.bind(recompile_stub);
    asm.mov(X0, SHARED);
    asm.mov(X1, TH);
    asm.mov(X3, BASE);
    asm.mov(X4, Gpr::ZR);
    let recompile_fn: HelperFn = recompile;
    asm.imm(X16, (recompile_fn as usize) as u64);
    asm.put(a::branch_reg(BranchReg::Blr, X16));
    asm.b(Target::Label(leave));

    // The trace entry's Rust half, likewise.
    asm.bind(trace_stub);
    let trace_fn: TraceFn = enter_trace;
    asm.imm(X16, (trace_fn as usize) as u64);
    asm.put(a::branch_reg(BranchReg::Br, X16));

    // The CPU sampler's frame-change half, likewise.
    asm.bind(sample_stub);
    let sample_fn: SampleFn = sample;
    asm.imm(X16, (sample_fn as usize) as u64);
    asm.put(a::branch_reg(BranchReg::Br, X16));

    // The return address leads to the caller's cold miss. Success tail-transfers into
    // the callee with an ordinary, fully initialized guest frame, not a native frame.
    // X2 = caller continuation, X3 = canonical narrow call word; preserve both on miss.
    let js_calls = [false, true].map(|method| {
        let (entry, adjust, miss, finish) = (asm.label(), asm.label(), asm.label(), asm.label());
        asm.bind(entry);
        asm.put(a::shift_imm(Shift::Lsr, W, X9, X3, 24));
        asm.put(a::add_shifted(AddSub::Add, X, X9, BASE, X9, Shift::Lsl, 3));
        asm.ldr(X0, X9, -16);
        asm.tag(X5, X0);
        asm.cmp_tag(X5, FUNC_HI);
        asm.b_cond(Cond::Ne, miss);
        asm.put(a::logical_imm(Logic::And, X, X5, X0, Value::PAYLOAD_MASK));
        asm.put(a::shift_imm(Shift::Lsr, W, X6, X3, 16));
        asm.put(a::logical_imm(Logic::And, W, X6, X6, 255));
        // The callee's `KBASE`: its arities and entry word are in the header before it.
        asm.ldr(X8, X5, FUNC_KBASE);
        if method {
            let (receiver, compare) = (asm.label(), asm.label());
            asm.ldr(X10, X9, 0);
            asm.imm(X16, NO_SELF);
            asm.put(a::cmp(X, X10, X16, Shift::Lsl, 0));
            asm.b_cond(Cond::Ne, receiver);
            asm.add_const(X9, X9, 8);
            asm.mem(IntMem::Ldrh, X7, X8, K_ARITY);
            asm.b(Target::Label(compare));
            asm.bind(receiver);
            asm.add_const(X6, X6, 1);
            asm.mem(IntMem::Ldrh, X7, X8, K_RECEIVER_ARITY);
            asm.bind(compare);
        } else { asm.mem(IntMem::Ldrh, X7, X8, K_ARITY); }
        let bound = asm.label();
        asm.put(a::cmp(W, X7, X6, Shift::Lsl, 0));
        asm.b_cond(Cond::Eq, bound);
        // Missing parameters (or no fast arity at all) take the runtime's binder.
        asm.b_cond(Cond::Hi, adjust);
        // More arguments than parameters: JS code binds the first `arity` and drops the
        // rest, which nothing reads (a fast arity rules out `arguments` and rest
        // parameters). Python code raises, through the runtime path.
        asm.ldr(X8, X5, FUNC_CODE);
        asm.mem(IntMem::LdrW, X8, X8, vm::code::Code::FLAGS_OFFSET as i64);
        asm.tbz(false, X8, compiler::CodeFlags::JS.bits().trailing_zeros(), adjust);
        asm.mov(X6, X7);
        asm.bind(bound);
        asm.mem(IntMem::LdrW, X7, TH, TH_DEPTH);
        asm.mem(IntMem::LdrW, X10, TH, TH_LIMIT);
        asm.put(a::cmp(W, X7, X10, Shift::Lsl, 0));
        asm.b_cond(Cond::Hs, miss);
        asm.add_const(X7, X7, 1);
        asm.mem(IntMem::StrW, X7, TH, TH_DEPTH);
        asm.put(a::shift_imm(Shift::Lsr, W, X7, X3, 8));
        asm.put(a::logical_imm(Logic::And, W, X7, X7, 255));
        asm.put(a::logical_reg(Logic::Orr, X, X7, X7, X6, Shift::Lsl, 32));
        asm.put(a::ldst_pair(PairOp::StpX, BASE, X2, PairAddr::Offset(X9, CALLER_BASE)));
        asm.put(a::ldst_pair(PairOp::StpX, X0, X7, PairAddr::Offset(X9, FUNC)));
        asm.mov(BASE, X9);
        asm.b(Target::Label(finish));
        asm.bind(adjust);
        asm.str(Gpr::LR, Gpr::FP, F_LR);
        asm.mov(X0, TH);
        asm.mov(X1, BASE);
        let helper = if method { js::push_call::<true> as *const () } else { js::push_call::<false> as *const () };
        asm.imm(X16, helper.addr() as u64);
        asm.put(a::branch_reg(BranchReg::Blr, X16));
        asm.ldr(Gpr::LR, Gpr::FP, F_LR);
        asm.cbz(false, X, X0, miss);
        asm.mov(BASE, X0);
        asm.ldr(X5, BASE, FUNC);
        asm.put(a::logical_imm(Logic::And, X, X5, X5, Value::PAYLOAD_MASK));
        asm.bind(finish);
        asm.ldr(KBASE, X5, FUNC_KBASE);
        asm.ldr(X0, KBASE, K_ENTRY);
        asm.mem(IntMem::Ldrb, X16, TH, ALLOWED);
        asm.cbz(false, W, X16, exit_continue);
        asm.ldr(X16, KBASE, K_BASELINE);
        asm.cbz(false, X, X16, transfer);
        asm.ldr(X16, X16, record_offsets::ENTRY as i64);
        asm.put(a::branch_reg(BranchReg::Br, X16));
        asm.bind(miss);
        asm.put(a::branch_reg(BranchReg::Ret, Gpr::LR));
        entry
    });
    let returns = [false, true].map(|value| {
        let (entry, slow) = (asm.label(), asm.label());
        asm.bind(entry);
        let cont = asm.label();
        asm.put(a::ldst_pair(PairOp::LdpX, X11, X9, PairAddr::Offset(BASE, CALLER_BASE)));
        asm.put(a::tst_imm(X, X9, 3));
        asm.b_cond(Cond::Ne, cont);
        asm.ldr(X10, BASE, INFO);
        asm.tbz(true, X10, INFO_FRAME_OBJECT_BIT, slow);
        asm
            .put(a::logical_imm(Logic::And, X, X12, X10, 0xffff));
        asm.put(a::ldst(
            IntMem::StrX,
            X0,
            Addr::Index(X11, X12, IndexExt::Lsl, true),
        ));
        asm.mem(IntMem::LdrW, X13, TH, TH_DEPTH);
        asm.put(a::add_imm(AddSub::Sub, W, X13, X13, 1, false));
        asm.mem(IntMem::StrW, X13, TH, TH_DEPTH);
        asm.mov(BASE, X11);
        asm.mov(X0, X9);
        asm.b(Target::Label(transfer));
        asm.bind(cont);
        asm.put(a::logical_imm(Logic::And, X, X12, X9, 3));
        let continuation = asm.label();
        asm.put(a::cmp_imm(X, X12, abi::FrameKind::Entry as u32, false));
        asm.b_cond(Cond::Ne, continuation);
        // Returning to the native driver: no guest caller destination or tier transfer.
        asm.ldr(X10, BASE, INFO);
        asm.tbz(true, X10, INFO_FRAME_OBJECT_BIT, slow);
        asm.mem(IntMem::LdrW, X13, TH, TH_DEPTH);
        asm.put(a::add_imm(AddSub::Sub, W, X13, X13, 1, false));
        asm.mem(IntMem::StrW, X13, TH, TH_DEPTH);
        asm.b(Target::Label(exit_word));
        asm.bind(continuation);
        asm.put(a::cmp_imm(X, X12, abi::FrameKind::Cont as u32, false));
        asm.b_cond(Cond::Ne, slow);
        asm.ldr(X10, BASE, INFO);
        asm.tbz(true, X10, INFO_FRAME_OBJECT_BIT, slow);
        asm.put(a::shift_imm(Shift::Lsr, W, X12, X10, 16));
        let receiver = asm.label();
        if !value {
            // CONT_JS_NEW is an extended id: CONT_EMIT has the same low nibble.
            asm.put(a::cmp_imm(W, X12, u32::from(vm::frame::CONT_JS_NEW), false));
            asm.b_cond(Cond::Eq, receiver);
        }
        asm.put(a::logical_imm(
            Logic::And,
            X,
            X12,
            X12,
            u64::from(vm::frame::CONT_ID_MASK),
        ));
        let operator = asm.label();
        asm.put(a::cmp_imm(
            X,
            X12,
            u32::from(vm::frame::CONT_OPERATOR),
            false,
        ));
        asm.b_cond(Cond::Eq, operator);
        asm
            .put(a::cmp_imm(X, X12, u32::from(vm::frame::CONT_INIT), false));
        asm.b_cond(Cond::Ne, slow);
        if value {
            asm.imm(X16, NONE);
            asm.put(a::cmp(X, X0, X16, Shift::Lsl, 0));
            asm.b_cond(Cond::Ne, slow);
        }
        // JS `new` receiving None, or a successful Python __init__: the saved instance
        // directly below the header is the call result (vm::frame::return_cont).
        asm.bind(receiver);
        asm
            .ldr(X0, BASE, -((abi::FRAME_HEADER_SLOTS as i64 + 1) * 8));
        let popped = asm.label();
        asm.b(Target::Label(popped));
        // A binary operator's special method (`CONT_OPERATOR`, not a comparison) whose result
        // is not `NotImplemented`: the result is the instruction's value
        // (`number::operand_resume`).
        asm.bind(operator);
        let compare = 16 + vm::dunder::COMPARE_BIT.trailing_zeros();
        asm.tbz(true, X10, compare, slow);
        asm.imm(X16, Value::NOT_IMPLEMENTED.to_bits());
        asm.put(a::cmp(X, X0, X16, Shift::Lsl, 0));
        asm.b_cond(Cond::Eq, slow);
        // `x0` goes to the destination of the caller's instruction, which ends at `ret`.
        asm.bind(popped);
        asm
            .put(a::logical_imm(Logic::And, X, X12, X10, 0xffff));
        asm.put(a::ldst(
            IntMem::StrX,
            X0,
            Addr::Index(X11, X12, IndexExt::Lsl, true),
        ));
        asm.mem(IntMem::LdrW, X13, TH, TH_DEPTH);
        asm.put(a::add_imm(AddSub::Sub, W, X13, X13, 1, false));
        asm.mem(IntMem::StrW, X13, TH, TH_DEPTH);
        asm.mov(BASE, X11);
        asm.put(a::logical_imm(Logic::And, X, X0, X9, !3));
        asm.b(Target::Label(transfer));
        asm.bind(slow);
        asm.put(a::branch_reg(BranchReg::Ret, Gpr::LR));
        entry
    });
    // Each site passes the Rust leaf's ABI. A native hit returns straight to the site;
    // a miss tail-calls the existing runtime probe with its arguments unchanged.
    let js_slots = js::Slot::ALL.map(|slot| {
        let (entry, probe, result, miss) = (asm.label(), asm.label(), asm.label(), asm.label());
        asm.bind(entry);
        let store = matches!(slot, js::Slot::SetProp | js::Slot::SetElem);
        let property = !matches!(slot, js::Slot::GetElem | js::Slot::SetElem);
        if property { asm.js_dict_slot(store, slot == js::Slot::GetProp, probe, miss); } else { asm.js_array_slot(store, probe); }
        asm.bind(result);
        if store { asm.imm(X0, NONE); }
        if slot == js::Slot::LoadMethod { asm.js_method_window(miss); }
        asm.put(a::branch_reg(BranchReg::Ret, Gpr::LR));
        asm.bind(probe);
        if !store {
            asm.js_hash_read(property, miss);
            asm.b(Target::Label(result));
        }
        asm.bind(miss);
        asm.mov(X0, TH);
        asm.imm(X16, slot.helper().addr() as u64);
        asm.put(a::branch_reg(BranchReg::Br, X16));
        entry
    });
    // The shared slow paths (`Cold`). A site enters with `bl` and gets x16 back: 0 when the
    // instruction completed and the tier is still allowed (continue after it), 1 for its
    // generic step, 2 when the tier was switched off (continue in the interpreter after it).
    // A raise leaves from here. The helpers' sites pass the instruction's execution address
    // in x17 and its destination's byte offset in x5, which the stub keeps on the stack
    // across the call with its return address.
    let (finish, missing, raise, off) = (asm.label(), asm.label(), asm.label(), asm.label());
    let mut miss_count = None;
    let cold = Cold::ALL.map(|cold| {
        let entry = asm.label();
        asm.bind(entry);
        let helper = match cold {
            Cold::Bigint => {
                // Two heap operands in x0 and x1 (tags in x2 and x3), the operator in w4.
                asm.cmp_tag(X2, HEAP_HI);
                asm.and_cmp_tag(X3, HEAP_HI);
                asm.b_cond(Cond::Ne, missing);
                asm.mov(X2, X1);
                asm.mov(X1, X0);
                asm.mov(X3, X4);
                let helper: unsafe extern "C" fn(*mut Thread, Value, Value, u32) -> u64 = js::bigint_binop;
                helper as usize
            }
            Cold::Concat => {
                // A string operand in x1 or x2.
                let call = asm.label();
                asm.tag(X3, X1);
                asm.cmp_tag(X3, STR_HI);
                asm.b_cond(Cond::Eq, call);
                asm.tag(X3, X2);
                asm.cmp_tag(X3, STR_HI);
                asm.b_cond(Cond::Ne, missing);
                asm.bind(call);
                let helper: unsafe extern "C" fn(*mut Thread, Value, Value) -> u64 = js::concat;
                helper as usize
            }
            Cold::IcMiss => {
                // The miss counter's address in x9, the misses to add in w11 (1 from this
                // entry), the instruction's address in x2: the recompilation runs before it
                // when the count crosses `RECOMPILE_MISSES`, else the stub returns.
                let add = asm.label();
                asm.put(a::move_wide(MoveWide::Movz, W, X11, 1, 0));
                // `Misses` is a stub of its own, so a region of its own to the crash unwinder,
                // which decodes forward within one region: branch there, don't fall through.
                asm.b(Target::Label(add));
                asm.bind(add);
                asm.mem(IntMem::LdrW, X10, X9, 0);
                asm.put(a::add_shifted(AddSub::Add, W, X10, X10, X11, Shift::Lsl, 0));
                asm.mem(IntMem::StrW, X10, X9, 0);
                asm.put(a::add_imm(AddSub::Sub, W, X10, X10, RECOMPILE_MISSES, false));
                asm.put(a::cmp(W, X10, X11, Shift::Lsl, 0));
                asm.b_cond(Cond::Lo, recompile_stub);
                asm.put(a::branch_reg(BranchReg::Ret, Gpr::LR));
                miss_count = Some(add);
                return entry;
            }
            // Bound inside `IcMiss`, which comes first.
            Cold::Misses => return miss_count.unwrap_or(entry),
        };
        asm.put(a::ldst_pair(PairOp::StpX, X17, BASE, PairAddr::Offset(TH, TH_PC)));
        asm.put(a::ldst_pair(PairOp::StpX, X5, Gpr::LR, PairAddr::Pre(Gpr::SP, -16)));
        asm.mov(X0, TH);
        asm.imm(X16, helper as u64);
        asm.put(a::branch_reg(BranchReg::Blr, X16));
        asm.put(a::ldst_pair(PairOp::LdpX, X5, Gpr::LR, PairAddr::Post(Gpr::SP, 16)));
        asm.b(Target::Label(finish));
        entry
    });
    asm.bind(finish);
    asm.imm(X16, Value::MISSING.to_bits());
    asm.put(a::cmp(X, X0, X16, Shift::Lsl, 0));
    asm.b_cond(Cond::Eq, missing);
    asm.imm(X16, Value::ERR.to_bits());
    asm.put(a::cmp(X, X0, X16, Shift::Lsl, 0));
    asm.b_cond(Cond::Eq, raise);
    asm.put(a::ldst(IntMem::StrX, X0, Addr::Index(BASE, X5, IndexExt::Lsl, false)));
    asm.mem(IntMem::Ldrb, X17, TH, ALLOWED);
    asm.cbz(false, W, X17, off);
    asm.put(a::mov(X, X16, Gpr::ZR));
    asm.put(a::branch_reg(BranchReg::Ret, Gpr::LR));
    asm.bind(off);
    asm.imm(X16, 2);
    asm.put(a::branch_reg(BranchReg::Ret, Gpr::LR));
    asm.bind(missing);
    asm.imm(X16, 1);
    asm.put(a::branch_reg(BranchReg::Ret, Gpr::LR));
    asm.bind(raise);
    asm.imm(X0, vm::jit_api::EXIT_RAISE);
    asm.b(Target::Label(exit_word));
    let labels = asm.labels.clone();
    let (bytes, positions, far, _) = asm.finish()?;
    if !far.is_empty() || labels.contains(&UNBOUND_LABEL) {
        return None;
    }
    let at = |label: Label| positions[label.0] as usize * 4;
    Some((
        bytes,
        RuntimeOffsets {
            direct: at(direct),
            trampoline: at(trampoline),
            exit_continue: at(exit_continue),
            exit_word: at(exit_word),
            transfer: at(transfer),
            leave: at(leave),
            step: at(step_stub),
            service: at(service_stub),
            enter_trace: at(trace_stub),
            recompile: at(recompile_stub),
            run: at(run),
            run_header: at(run_header),
            run_canonical: at(run_canonical),
            sample: at(sample_stub),
            js_slots: js_slots.map(at),
            js_calls: js_calls.map(at),
            returns: returns.map(at),
            cold: cold.map(at),
        },
    ))
}

/// The signature of the Rust halves [`step`] and [`service`].
type HelperFn =
    unsafe extern "C" fn(*const Shared, *mut Thread, *const Ins, *mut Value, *const Ins) -> u64;

/// Bytes of an activation's native frame: the frame record, then the words a generic step
/// reloads after the stepping handler (which preserves only `fp`). The slots are stored and
/// loaded in pairs: the shared block (`x19`) at [`F_SHARED`] with the thread's dispatch
/// table (`x23`) at +8, TH (`x24`) at [`F_TH`] with the quick-step table (`x26`) at +8,
/// BASE at [`F_BASE`] with KBASE at +8.
pub const ACTIVATION: i64 = 96;
/// Activation-frame slot of the shared block (`x19`; the dispatch table follows).
pub const F_SHARED: i64 = 16;
/// Activation-frame slot of TH (`x24`; the quick-step table follows).
const F_TH: i64 = 32;
/// Activation-frame slot of the interpreter link.
const F_INTERP: i64 = 48;
/// Activation-frame slot where a generic step keeps BASE (KBASE follows).
const F_BASE: i64 = 56;
/// Activation-frame slot where the transfer keeps the pc of a function-entry trace it enters.
const F_PC: i64 = 72;
/// Activation-frame slot where a generic run keeps the link register of its function's
/// `bl`.
const F_LR: i64 = 80;
/// Activation-frame slot where `run_header` keeps the canonical word across its call.
const F_CANON: i64 = 88;
/// The quick-step table register.
const QUICK: Gpr = reg(26);
/// The thread's shared interpreter.
const INTERP: Gpr = reg(27);

/// Pushes an activation's frame (`fp` points at it) with the shared block, the dispatch
/// table, TH, the quick-step table and the interpreter link in their slots.
fn activation_frame(asm: &mut Asm) {
    asm.put(a::add_imm(
        AddSub::Sub,
        X,
        Gpr::SP,
        Gpr::SP,
        ACTIVATION as u32,
        false,
    ));
    asm.put(a::ldst_pair(
        PairOp::StpX,
        Gpr::FP,
        Gpr::LR,
        PairAddr::Offset(Gpr::SP, 0),
    ));
    asm.mov(Gpr::FP, Gpr::SP);
    asm.ldr(QUICK, SHARED, SHARED_QUICK);
    asm.ldr(INTERP, TH, TH_INTERP);
    asm.put(a::ldst_pair(
        PairOp::StpX,
        SHARED,
        TABLE,
        PairAddr::Offset(Gpr::SP, F_SHARED),
    ));
    asm.put(a::ldst_pair(
        PairOp::StpX,
        TH,
        QUICK,
        PairAddr::Offset(Gpr::SP, F_TH),
    ));
    asm.str(INTERP, Gpr::SP, F_INTERP);
}

/// Pops an activation's frame (direct activations, before leaving to the interpreter).
fn pop_activation(asm: &mut Asm) {
    asm.put(a::ldst_pair(
        PairOp::LdpX,
        Gpr::FP,
        Gpr::LR,
        PairAddr::Offset(Gpr::SP, 0),
    ));
    asm.put(a::add_imm(
        AddSub::Add,
        X,
        Gpr::SP,
        Gpr::SP,
        ACTIVATION as u32,
        false,
    ));
}

/// The callee-saved register pairs the trampoline saves above its frame record.
pub const SAVED_PAIRS: [(u8, u8); 5] = [(19, 20), (21, 22), (23, 24), (25, 26), (27, 28)];

/// One function being compiled.
/// Value already live in `X0` on linear fall-through from the preceding instruction's hot path.
/// `Int(slot)` also guarantees `X0` is a proven immediate int with `X2` holding its shifted tag
/// (`X0 >> 47`). Non-fall-through entries (jumps, slow paths, transfers, OSR, trace exits) enter
/// at `self.pcs[pc]`, which reloads and validates from the frame slot.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Cached {
    None,
    Value(usize),
    Int(usize),
}

struct Compiler<'a, 'b> {
    asm: Asm,
    input: &'a Input<'b>,
    /// A label per word (and one past the end).
    pcs: Vec<Label>,
    /// The slow path of each instruction (its generic step), once emitted.
    slow: Vec<Option<Label>>,
    /// The veneers.
    to_transfer: Label,
    to_continue: Label,
    to_leave: Label,
    /// `EXIT_RAISE` to the driver, shared by the code's raising sites.
    to_raise: Label,
    /// Bodies whose run stops are known only once all templates have been selected.
    pending: Vec<(Label, usize, usize, bool)>,
    /// The instructions compiled as generic steps, with their (quickened) opcodes.
    generic: Vec<(usize, Op)>,
    /// The generic runs found by the first pass.
    runs: Runs,
    /// Register-cached result of the immediately preceding hot instruction.
    cached: Cached,
}

/// Emit each template once. Generic entries and template misses use cold bodies;
/// bind those after selection, when adjacent generic instructions can be coalesced.
pub fn assemble(input: &Input<'_>) -> Option<Assembled> {
    match assemble_with(input, false) {
        Ok(assembled) => Some(assembled),
        // A function too long for `tbz`'s range: its test-bit branches as an inverse test
        // over a `b` each (`Asm::long_tests`).
        Err(Unfinished::TestRange) => assemble_with(input, true).ok(),
        Err(Unfinished::Other) => None,
    }
}

/// [`assemble`], with every test-bit branch in its long form when `long_tests`.
fn assemble_with(input: &Input<'_>, long_tests: bool) -> Result<Assembled, Unfinished> {
    let words = input.canon.len();
    let mut asm = Asm::for_words(words);
    asm.long_tests = long_tests;
    // The labels of the words come first: label `pc` is word `pc`'s.
    asm.labels.resize(words + 1, UNBOUND_LABEL);
    let pcs: Vec<Label> = (0..=words).map(Label).collect();
    let [to_transfer, to_continue, to_leave, to_raise] =
        core::array::from_fn(|_| asm.label());
    let mut compiler = Compiler {
        asm,
        input,
        pcs,
        slow: vec![None; words],
        to_transfer,
        to_continue,
        to_leave,
        to_raise,
        pending: Vec::with_capacity(words / 2),
        generic: Vec::with_capacity(words / 2),
        runs: Runs::default(),
        cached: Cached::None,
    };
    compiler.asm.bind(to_transfer);
    compiler.asm.b(Target::Far(Far::Transfer));
    compiler.asm.bind(to_continue);
    compiler.asm.b(Target::Far(Far::ExitContinue));
    compiler.asm.bind(to_leave);
    compiler.asm.b(Target::Far(Far::Leave));
    compiler.asm.bind(to_raise);
    compiler.asm.imm(X0, vm::jit_api::EXIT_RAISE);
    compiler.asm.b(Target::Far(Far::ExitWord));
    let plans = region::plans(input);
    // Each region's state has its final address before its code names it.
    let js_regions: Box<[super::RegionState]> = plans
        .iter()
        .map(|plan| super::RegionState::new(plan.header() as u32, plan.is_branchy()))
        .collect();
    let mut regions = plans.into_iter().zip(js_regions.iter()).peekable();
    let mut starts = Vec::with_capacity(words);
    let mut pc = 0;
    while pc < words {
        let len = instruction_len(input.canon, pc).ok_or(Unfinished::Other)?;
        if pc + len > words {
            cold_path();
            return Err(Unfinished::Other);
        }
        starts.push(pc);
        let incoming = if regions.peek().is_some_and(|(plan, _)| plan.header() == pc) {
            compiler.bind_here(pc);
            let (plan, state) = regions.next().expect("peeked region");
            region::emit(&mut compiler, &plan, state);
            Cached::None
        } else {
            compiler.cached
        };
        compiler.cached = Cached::None;
        compiler.instruction(pc, len, incoming);
        pc += len;
    }
    let end = compiler.pcs[words];
    compiler.asm.bind(end);
    compiler.asm.put(Ok(a::brk(0)));
    if !input.stress && !compiler.generic.is_empty() {
        compiler.runs = Runs::of(input.canon, &compiler.generic).ok_or(Unfinished::Other)?;
    }
    compiler.asm.section = Section::Cold;
    for (label, pc, len, miss) in core::mem::take(&mut compiler.pending) {
        compiler.asm.bind(label);
        let next = pc + len;
        let (stop, quickening) = compiler.runs.at(if miss { next } else { pc }).unwrap_or_else(|| {
            let count = !miss && input.exec_op(pc).or_else(|| input.canon[pc].op()).is_some_and(quickens);
            (next, u32::from(count))
        });
        if quickening != 0 { compiler.count_misses(pc, quickening); }
        compiler.emit_step(pc, len, miss, stop);
        compiler.asm.b(Target::Label(compiler.pcs[stop]));
    }
    let pcs = compiler.pcs;
    let generic = core::mem::take(&mut compiler.generic);
    let (bytes, positions, far, pool) = compiler.asm.finish_checked()?;
    let mut map = vec![0_u32; words];
    for start in starts {
        map[start] = positions[pcs[start].0].checked_mul(4).ok_or(Unfinished::Other)?;
    }
    let hot = positions[pcs[words].0] as usize * 4;
    Scratch::keep(Scratch { labels: positions, ..Scratch::default() });
    Ok(Assembled {
        js_regions,
        bytes,
        map,
        far,
        generic,
        hot,
        pool,
    })
}

/// The signed condition under which two shifted int payloads compare as `cmp`.
const fn js_cond(cmp: JsCmp) -> Cond {
    match cmp {
        JsCmp::Eq => Cond::Eq,
        JsCmp::Ne => Cond::Ne,
        JsCmp::Lt => Cond::Lt,
        JsCmp::Le => Cond::Le,
        JsCmp::Gt => Cond::Gt,
        JsCmp::Ge => Cond::Ge,
    }
}

impl Compiler<'_, '_> {
    /// Binds `self.pcs[pc]` at the current hot cursor if not already bound.
    fn bind_here(&mut self, pc: usize) {
        if self.asm.labels[self.pcs[pc].0] == UNBOUND_LABEL {
            self.asm.bind(self.pcs[pc]);
        }
    }

    /// The template of the instruction at word `pc`, `len` words long.
    fn instruction(&mut self, pc: usize, len: usize, mut incoming: Cached) {
        if self.input.entry_traces && self.input.shape.returns[pc] {
            self.bind_here(pc);
            incoming = Cached::None;
            // A native or inline call can fall through without visiting transfer.
            self.asm.add_const(X0, KBASE, self.delta(pc));
            self.asm.mem(IntMem::Ldrb, X9, X0, 0);
            self.asm.put(a::cmp_imm(W, X9, u32::from(vm::jit_api::JSTITCH), false));
            self.asm.b_cond(Cond::Eq, self.to_continue);
        }
        let ins = self.input.canon[pc];
        let Some(canonical) = ins.op() else {
            self.bind_here(pc);
            self.emit_step(pc, len, false, pc + len);
            return;
        };
        // The quickened form in the execution copy, when it belongs to the canonical's
        // family (an anchor byte is no opcode: the canonical form is compiled).
        let op = self
            .input
            .exec_op(pc)
            .filter(|quick| quick.canonical() == canonical)
            .unwrap_or(canonical);
        if unlikely(self.input.profiled)
            && let Some(charge) = vm::cpu_profile::frame_change(op)
        {
            self.bind_here(pc);
            incoming = Cached::None;
            self.sample_point(pc, charge);
        }
        let dual_entry = pc != 0
            && incoming != Cached::None
            && matches!(
                (op, canonical),
                (Op::RETURN | Op::JS_BR_CMP | Op::JS_UNARY, _)
                    | (_, Op::JS_BINOP | Op::JS_BINOP_K)
            );
        if !dual_entry {
            self.bind_here(pc);
            incoming = Cached::None;
        }
        let done = match op {
            Op::MOVE => self.move_slot(ins.a(), ins.d(), BASE),
            Op::LOAD_CONST => self.move_slot(ins.a(), ins.d(), KBASE),
            Op::LOAD_SMALLINT => Value::int(ins.sd() as i64)
                .is_some_and(|value| self.store_bits(ins.a(), value.to_bits())),
            Op::LOAD_NONE => self.store_bits(ins.a(), NONE),
            Op::LOAD_BOOL => self.store_bits(ins.a(), if ins.d() != 0 { TRUE } else { FALSE }),
            Op::JMP => self.jump(pc, len, ins.sd()),
            Op::BR_TRUE => self.branch_truth(pc, len, ins.a(), ins.sd(), true),
            Op::BR_FALSE => self.branch_truth(pc, len, ins.a(), ins.sd(), false),
            Op::BR_CMP_VV => self.branch_compare(pc, len, ins, false),
            Op::BR_CMP_VK => self.branch_compare(pc, len, ins, true),
            Op::JS_BR_TRUTHY => self.js_branch_truth(pc, len, ins),
            Op::JS_BR_CMP => self.js_branch_compare(pc, len, ins, incoming),
            _ if matches!(canonical, Op::JS_BINOP | Op::JS_BINOP_K) => {
                self.js_arith(pc, len, ins, incoming)
            }
            Op::JS_UNARY => self.js_unary(pc, len, ins, incoming),
            _ if matches!(
                canonical,
                Op::JS_GET_PROP | Op::JS_SET_PROP | Op::JS_LOAD_METHOD | Op::JS_GET_ELEM
                    | Op::JS_SET_ELEM
            ) => self.cached_access(pc, len, ins, canonical),
            Op::BUILD_DICT_SHAPE | Op::BUILD_LIST | Op::BUILD_TUPLE => {
                self.build_literal(pc, len, ins, op)
            }
            Op::LOAD_ATTR_DICT | Op::LOAD_ATTR_CLASS | Op::LOAD_ATTR_POLY => {
                self.load_attr(pc, len, ins, op)
            }
            Op::LOAD_METHOD_FUNC | Op::LOAD_METHOD_POLY => self.load_method(pc, len, ins, op),
            Op::STORE_ATTR_DICT => self.store_attr(pc, len, ins),
            Op::ITER_NEXT_LIST => self.iter_list(pc, len, ins, false),
            Op::ITER_NEXT_TUPLE => self.iter_list(pc, len, ins, true),
            Op::ITER_NEXT_STR => self.iter_str(pc, len, ins),
            Op::CLEAR => self.clear(ins),
            Op::LIST_APPEND => self.list_append(pc, len, ins),
            Op::GET_ITER => self.get_iter(pc, len, ins),
            Op::NOT | Op::BOOL => self.truth_value(pc, len, ins, op == Op::NOT),
            Op::POS | Op::INVERT => self.pos_or_invert(pc, len, ins, op == Op::INVERT),
            Op::NEG => self.neg(pc, len, ins),
            Op::UNPACK => self.unpack(pc, len, ins),
            // A canonical `GET_ITEM`/`SET_ITEM` the interpreter did not specialise holds
            // keys its templates miss on (slices): the generic step, counted toward a
            // recompilation once the site quickens.
            Op::GET_ITEM_LIST_INT | Op::GET_ITEM_TUPLE_INT | Op::GET_ITEM_STR_INT => {
                self.get_item(pc, len, ins, Operand::R(ins.c()))
            }
            Op::GET_ITEM_K => self.get_item(pc, len, ins, Operand::K(ins.c())),
            Op::GET_ITEM_DICT => self.get_dict(pc, len, ins, Operand::R(ins.c())),
            Op::SET_ITEM_LIST_INT => self.set_item(pc, len, ins, Operand::R(ins.c())),
            Op::SET_ITEM_K => self.set_item(pc, len, ins, Operand::K(ins.c())),
            Op::SET_ITEM_DICT => self.set_dict(pc, len, ins),
            Op::DEL_ITEM => self.del_item(pc, len, ins),
            Op::ITER_NEXT_RANGE => self.iter_range(pc, len, ins),
            Op::ITER_NEXT_NATIVE => self.iter_next_native(pc, len, ins),
            Op::ITER_NEXT_GEN => self.iter_gen(pc, len, ins),
            Op::AITER_NEXT => self.async_next(pc, len, ins),
            Op::YIELD => self.yield_value(pc, len, ins),
            Op::SEND => self.send(pc, len, ins),
            Op::EXC_ENTER => self.exc_handled(pc, len, ins, true),
            Op::EXC_LEAVE => self.exc_handled(pc, len, ins, false),
            Op::EXC_MATCH => self.exception_match(pc, len, ins),
            Op::MAKE_FUNCTION => self.make_function(pc, len, ins),
            Op::LOAD_GLOBAL_CACHED => self.load_global(pc, len, ins),
            Op::CALL | Op::CALL_PY_EXACT if likely(!self.input.deopt) => {
                self.call(pc, len, ins, false)
            }
            Op::CALL_METHOD_NATIVE | Op::CALL_METHOD_LEAF if likely(!self.input.deopt) => {
                self.call_native_method(pc, len, ins)
            }
            Op::CALL_NATIVE if likely(!self.input.deopt) => self.call_native(pc, len, ins),
            Op::CALL_METHOD | Op::CALL_METHOD_PY_EXACT if likely(!self.input.deopt) => {
                self.call(pc, len, ins, true)
            }
            Op::RETURN => self.ret(pc, len, Some(ins.a()), incoming),
            Op::RETURN_NONE => self.ret(pc, len, None, Cached::None),
            Op::ENTER => self.enter(pc, len),
            Op::RESUME => self.store_bits(ins.a(), NONE),
            Op::NOP => true,
            Op::LOAD_CELL | Op::STORE_CELL | Op::CELL_REF => self.cell_op(pc, len, ins, op),
            Op::MAKE_CELL => self.make_cell(pc, len, ins),
            _ => {
                if let Some((cmp, operands)) = value_cmp(op, ins, self.input.canon, pc) {
                    self.value_compare(pc, len, ins.a(), cmp, operands)
                } else {
                    Arith::of(op).is_some_and(|(arith, form)| {
                        let operands = match form {
                            Form::Vv => (Operand::R(ins.b()), Operand::R(ins.c())),
                            Form::Vk => (Operand::R(ins.b()), Operand::K(ins.c())),
                            Form::Kv => (Operand::K(ins.c()), Operand::R(ins.b())),
                        };
                        self.arith(pc, len, ins.a(), operands, arith)
                    })
                }
            }
        };
        if !done {
            self.bind_here(pc);
            self.cached = Cached::None;
            self.generic.push((pc, op));
            let label = self.asm.label();
            self.asm.b(Target::Label(label));
            self.pending.push((label, pc, len, false));
        }
        debug_assert!(self.asm.labels[self.pcs[pc].0] != UNBOUND_LABEL);
    }

    /// A frame change of code compiled while the CPU sampler runs: the timer's pending request
    /// (`Thread::POLL_CPU_PROFILE`) takes its sample before the instruction ([`sample`]),
    /// charging `charge`'s frame. Nothing is live in scratch registers at an instruction's start.
    fn sample_point(&mut self, pc: usize, charge: Charge) {
        let take = self.asm.label();
        let back = self.asm.label();
        self.asm.mem(IntMem::LdrW, X12, TH, TH_POLL);
        self.asm
            .tbz(true, X12, Thread::POLL_CPU_PROFILE.trailing_zeros(), take);
        self.asm.bind(back);
        let section = core::mem::replace(&mut self.asm.section, Section::Cold);
        self.asm.bind(take);
        self.asm.mov(X0, SHARED);
        self.asm.mov(X1, TH);
        self.asm.add_const(X2, KBASE, self.delta(pc));
        self.asm.mov(X3, BASE);
        self.asm.imm(X4, u64::from(charge == Charge::Caller));
        self.asm.branch(a::bl(0), Target::Far(Far::Sample));
        self.asm.b(Target::Label(back));
        self.asm.section = section;
    }

    /// Adds `count` to the inline-cache misses; crossing [`RECOMPILE_MISSES`] compiles the code
    /// again before the instruction at `pc` runs.
    fn count_misses(&mut self, pc: usize, count: u32) {
        let count = count.min(4095);
        if self.asm.section == Section::Cold {
            // Already out of line (a slow path): the shared counter, which runs the
            // recompilation when crossing and else returns.
            self.asm.imm(X9, self.input.misses as u64);
            self.asm.put(a::move_wide(MoveWide::Movz, W, X11, count as u16, 0));
            self.asm.add_const(X2, KBASE, self.delta(pc));
            self.asm.branch(a::bl(0), Target::Far(Far::Cold(Cold::Misses)));
            return;
        }
        self.asm.imm(X9, self.input.misses as u64);
        self.asm.mem(IntMem::LdrW, X10, X9, 0);
        self.asm
            .put(a::add_imm(AddSub::Add, W, X10, X10, count, false));
        self.asm.mem(IntMem::StrW, X10, X9, 0);
        self.asm.put(a::add_imm(
            AddSub::Sub,
            W,
            X11,
            X10,
            RECOMPILE_MISSES,
            false,
        ));
        self.asm.put(a::cmp_imm(W, X11, count, false));
        let recompile = self.asm.label();
        self.asm.b_cond(Cond::Lo, recompile);
        self.asm.section = Section::Cold;
        self.asm.bind(recompile);
        self.recompile_call(pc);
        self.asm.section = Section::Hot;
    }

    /// Calls [`super::recompile`] for the instruction at `pc` (nothing of it has run), then
    /// the transfer to it.
    fn recompile_call(&mut self, pc: usize) {
        self.asm.add_const(X2, KBASE, self.delta(pc));
        self.asm.b(Target::Far(Far::Recompile));
    }

    /// The execution-copy address of word `pc`, relative to KBASE.
    const fn delta(&self, pc: usize) -> i64 {
        self.input.pc_delta(pc)
    }

    /// The generic step of the instructions from `pc` (`len` words) up to the word `stop` in
    /// the current section; control falls through when it reached `stop` in the same frame.
    /// `miss`: the instruction at `pc` is a template's miss. Under `--baseline-stress`,
    /// `stop` is `pc + len`.
    fn emit_step(&mut self, pc: usize, len: usize, miss: bool, stop: usize) {
        if let Some(counters) = self.input.step_counts {
            // `--jit-dump=trace`: count the run's instructions by (quickened) opcode, generic
            // steps in the first 256 counters, template misses in the second.
            let mut at = pc;
            while at < stop {
                let op = self.input.exec_op(at).or_else(|| self.input.canon[at].op());
                let bank = if miss && at == pc { 256 } else { 0 };
                let index = op.map_or(0, |op| op as usize) + bank;
                self.asm.imm(X16, (counters + index * 8) as u64);
                self.asm.ldr(X17, X16, 0);
                self.asm.put(a::add_imm(AddSub::Add, X, X17, X17, 1, false));
                self.asm.str(X17, X16, 0);
                at += instruction_len(self.input.canon, at).unwrap_or(stop - at);
            }
        }
        if self.input.stress {
            self.asm.mov(X0, SHARED);
            self.asm.mov(X1, TH);
            self.asm.add_const(X2, KBASE, self.delta(pc));
            self.asm.mov(X3, BASE);
            self.asm
                .put(a::add_imm(AddSub::Add, X, X4, X2, (len * 4) as u32, false));
            self.asm.branch(a::bl(0), Target::Far(Far::Step));
            let leave = self.to_leave;
            self.asm.cbz(true, X, X0, leave);
        } else {
            self.quick_step(pc, stop);
        }
    }

    /// The generic run inline: the first instruction's quick-run handler called with the
    /// interpreter's own registers (`pc` past the core word, BASE, KBASE, the run's `stop`
    /// word as `dispatch`, TH, `ins`); the handlers run the instructions up to `stop`,
    /// publishing what they need as in the interpreter. Then the tier's registers come back
    /// from the activation frame, and the handlers' `RUN_STOP` (the stop reached in the same
    /// frame, the tier allowed) continues; anything else goes to the transfer or leaves the
    /// driver. An anchor byte at a loop header, the entry or a call's return address
    /// runs its canonical word instead (no saved-byte lookup).
    fn quick_step(&mut self, pc: usize, stop: usize) {
        self.asm.add_const(HPC, KBASE, self.delta(pc) + 4);
        self.asm.add_const(X17, HPC, ((stop - pc - 1) * 4) as i64);
        let loops = self.input.code.loops();
        let header = pc <= 1
            || self.input.shape.returns[pc]
            || loops.contains(&(pc as u32))
            || (pc > 0 && loops.contains(&(pc as u32 - 1)));
        if header {
            self.asm.imm(X9, u64::from(self.input.canon[pc].bits()));
            let canonical = self.input.canon[pc].op();
            let stub = if canonical.is_some_and(quickened_family) {
                Far::RunHeader
            } else {
                Far::RunCanonical
            };
            self.asm.branch(a::bl(0), Target::Far(stub));
        } else {
            self.asm.branch(a::bl(0), Target::Far(Far::Run));
        }

    }

    /// The instruction's slow path: its generic step in the cold section, together with the
    /// generic run that follows it, then the instruction after them.
    fn slow(&mut self, pc: usize, len: usize) -> Label {
        if let Some(label) = self.slow[pc] {
            return label;
        }
        let label = self.asm.label();
        self.pending.push((label, pc, len, true));
        self.slow[pc] = Some(label);
        label
    }

    /// The slow path of an inline-cache template: counts the miss (at [`RECOMPILE_MISSES`] the
    /// code is compiled again from its quickened state), then the generic step.
    fn ic_slow(&mut self, pc: usize, len: usize) -> Label {
        let slow = self.slow(pc, len);
        let label = self.asm.label();
        let section = core::mem::replace(&mut self.asm.section, Section::Cold);
        self.asm.bind(label);
        self.asm.imm(X9, self.input.misses as u64);
        self.asm.add_const(X2, KBASE, self.delta(pc));
        self.asm.branch(a::bl(0), Target::Far(Far::Cold(Cold::IcMiss)));
        self.asm.b(Target::Label(slow));
        self.asm.section = section;
        label
    }

    /// Where a taken jump from `pc` to `target` goes: the target, or for a backward jump a
    /// cold back edge (hot counter and poll, design §5.3) before it.
    fn taken(&mut self, pc: usize, target: usize) -> Label {
        if target > pc {
            return self.pcs[target];
        }
        let label = self.asm.label();
        let section = core::mem::replace(&mut self.asm.section, Section::Cold);
        self.asm.bind(label);
        self.back_edge(pc, target);
        self.asm.section = section;
        label
    }

    /// The completed backward jump from `latch` to `target` in the current section, as
    /// `slow::poll_after!`: the header's hot counter ticks, and when it trips or a poll is
    /// pending a cold call of [`super::service`] runs the trip and the poll; then the jump.
    fn back_edge(&mut self, latch: usize, target: usize) {
        let service = self.asm.label();
        if self.input.counters {
            let header = self.input.code.at(target as u32);
            let slot = (self.input.code.hot_slot(header) * 2) as i64;
            self.asm.ldr(X9, KBASE, K_HOT);
            self.asm.mem(IntMem::Ldrh, X10, X9, slot);
            // Stores `counter - 1` and trips when the counter was 1, as `tick_loop`.
            self.asm.put(a::add_imm(AddSub::Subs, W, X11, X10, 1, false));
            self.asm.mem(IntMem::Strh, X11, X9, slot);
            self.asm.b_cond(Cond::Eq, service);
        }
        self.asm.mem(IntMem::LdrW, X12, TH, TH_POLL);
        self.asm.cbz(true, W, X12, service);
        let header = self.asm.label();
        self.asm.bind(header);
        let leave = self.to_leave;
        let section = if self.input.loop_traces {
            // A trace anchored at the header runs from here (design §9.3).
            let trace = self.asm.label();
            self.asm.add_const(X13, KBASE, self.delta(target));
            self.asm.mem(IntMem::Ldrb, X14, X13, 0);
            self.asm
                .put(a::cmp_imm(W, X14, u32::from(vm::jit_api::JLOOP), false));
            self.asm.b_cond(Cond::Eq, trace);
            self.asm.b(Target::Label(self.pcs[target]));
            let section = core::mem::replace(&mut self.asm.section, Section::Cold);
            self.asm.bind(trace);
            self.asm.mov(X0, SHARED);
            self.asm.mov(X1, TH);
            self.asm.mov(X2, X13);
            self.asm.mov(X3, BASE);
            self.asm.mov(X4, KBASE);
            self.asm.mov(X5, Gpr::ZR);
            self.asm.branch(a::bl(0), Target::Far(Far::EnterTrace));
            self.asm.cbz(true, X, X0, leave);
            self.asm.b(Target::Label(self.pcs[target]));
            section
        } else {
            // No trace engine: no anchor byte can appear at the header.
            self.asm.b(Target::Label(self.pcs[target]));
            core::mem::replace(&mut self.asm.section, Section::Cold)
        };
        self.asm.bind(service);
        self.asm.mov(X0, SHARED);
        self.asm.mov(X1, TH);
        self.asm.add_const(X2, KBASE, self.delta(latch));
        self.asm.mov(X3, BASE);
        self.asm.add_const(X4, KBASE, self.delta(target));
        self.asm.branch(a::bl(0), Target::Far(Far::Service));
        self.asm.cbz(true, X, X0, leave);
        self.asm.b(Target::Label(header));
        self.asm.section = section;
    }

    /// The jump target of an instruction at `pc` whose displacement `displacement` counts
    /// from the word after its `len` words; `None` outside the code.
    fn target(&self, pc: usize, len: usize, displacement: isize) -> Option<usize> {
        let target = (pc + len).checked_add_signed(displacement)?;
        (target < self.input.canon.len()).then_some(target)
    }

    /// `R[a] = <base>[d]` (BASE for `MOVE`, KBASE for `LOAD_CONST`).
    fn move_slot(&mut self, dest: usize, source: usize, base: Gpr) -> bool {
        if dest * 8 > MAX_SLOT_BYTES || source * 8 > MAX_SLOT_BYTES {
            return false;
        }
        self.asm.ldr(X0, base, source as i64 * 8);
        self.asm.str(X0, BASE, dest as i64 * 8);
        self.cached = Cached::Value(dest);
        true
    }

    /// `R[dest] = bits`.
    fn store_bits(&mut self, dest: usize, bits: u64) -> bool {
        if dest * 8 > MAX_SLOT_BYTES {
            return false;
        }
        self.asm.imm(X0, bits);
        self.asm.str(X0, BASE, dest as i64 * 8);
        self.cached = Cached::Value(dest);
        true
    }

    /// `JMP`.
    fn jump(&mut self, pc: usize, len: usize, displacement: isize) -> bool {
        let Some(target) = self.target(pc, len, displacement) else {
            return false;
        };
        if target > pc {
            self.asm.b(Target::Label(self.pcs[target]));
        } else {
            self.back_edge(pc, target);
        }
        true
    }

    /// `BR_TRUE`/`BR_FALSE` (`on_true`): bools, `None` and immediate ints decide here.
    fn branch_truth(
        &mut self,
        pc: usize,
        len: usize,
        source: usize,
        displacement: isize,
        on_true: bool,
    ) -> bool {
        let Some(target) = self.target(pc, len, displacement) else {
            return false;
        };
        if source * 8 > MAX_SLOT_BYTES {
            return false;
        }
        let slow = self.slow(pc, len);
        let taken = self.taken(pc, target);
        let next = self.pcs[pc + len];
        let (truthy, falsy) = if on_true {
            (taken, next)
        } else {
            (next, taken)
        };
        self.asm.ldr(X0, BASE, source as i64 * 8);
        self.truth(truthy, falsy, slow);
        true
    }

    /// Exact scalars and builtin containers decide here. Subclass truth hooks take `slow`.
    fn truth(&mut self, truthy: Label, falsy: Label, slow: Label) {
        self.asm.imm(X16, FALSE);
        self.asm
            .put(a::logical_reg(Logic::Eor, X, X1, X0, X16, Shift::Lsl, 0));
        self.asm.put(a::cmp_imm(X, X1, 1, false));
        self.asm.b_cond(Cond::Eq, truthy);
        self.asm.cbz(false, X, X1, falsy);
        self.asm.imm(X16, NONE);
        self.asm.put(a::cmp(X, X0, X16, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Eq, falsy);
        self.asm.tag(X2, X0);
        self.asm.cmp_tag(X2, INT_HI);
        let not_int = self.asm.label();
        let float = self.asm.label();
        self.asm.b_cond(Cond::Lo, float);
        self.asm.b_cond(Cond::Ne, not_int);
        self.asm.put(a::shift_imm(Shift::Lsl, X, X2, X0, 17));
        self.asm.cbz(false, X, X2, falsy);
        self.asm.b(Target::Label(truthy));
        self.asm.bind(not_int);
        // The exact bigint tag represents only non-immediate integers, never zero.
        for tag in [BIGINT_HI, FUNC_HI] {
            self.asm.cmp_tag(X2, tag);
            self.asm.b_cond(Cond::Eq, truthy);
        }
        self.asm.put(a::logical_imm(Logic::And, X, X3, X0, Value::PAYLOAD_MASK));
        for (tag, length) in [(LIST_HI, LIST_LEN), (TUPLE_HI, TUPLE_LEN), (STR_HI, STR_LENGTH), (DICT_HI, DICT_USED)] {
            let other = self.asm.label();
            self.asm.cmp_tag(X2, tag);
            self.asm.b_cond(Cond::Ne, other);
            if tag == DICT_HI {
                self.asm.mem(IntMem::Ldrb, X4, X3, DICT_MODE);
                self.asm.tbz(true, X4, objects::dict::MODE_INLINE.trailing_zeros(), slow);
                self.asm.tbz(true, X4, objects::dict::MODE_DETACHED.trailing_zeros(), slow);
            }
            self.asm.ldr(X4, X3, length);
            self.asm.cbz(false, X, X4, falsy);
            self.asm.b(Target::Label(truthy));
            self.asm.bind(other);
        }
        self.asm.b(Target::Label(slow));
        self.asm.bind(float);
        // Drop only the sign bit: both zeros are false, every NaN is true in Python.
        self.asm.put(a::shift_imm(Shift::Lsl, X, X2, X0, 1));
        self.asm.cbz(false, X, X2, falsy);
        self.asm.b(Target::Label(truthy));
    }

    /// The value of a constant operand (`None` for a register).
    fn constant(&self, operand: Operand) -> Option<Value> {
        match operand {
            Operand::R(_) => None,
            // SAFETY: a verified `K` operand indexes the code's constants, which live in its
            // K block at `KBASE` as long as the code.
            Operand::K(index) => Some(unsafe { self.input.code.kbase().add(index).read() }),
        }
    }

    /// Loads `operand` into `rd`.
    fn load(&mut self, rd: Gpr, operand: Operand) -> bool {
        let (base, index) = match operand {
            Operand::R(index) => (BASE, index),
            Operand::K(index) => (KBASE, index),
        };
        if index * 8 > MAX_SLOT_BYTES {
            return false;
        }
        self.asm.ldr(rd, base, index as i64 * 8);
        true
    }

    /// `BR_CMP_VV`/`BR_CMP_VK`: identity on any values, orderings on numbers (immediate ints
    /// exactly, any mix with a float in double precision).
    fn branch_compare(&mut self, pc: usize, len: usize, ins: Ins, constant: bool) -> bool {
        let Some(flags) = CmpFlags::from_u8(ins.c() as u8) else {
            return false;
        };
        let displacement = self.input.canon[pc + 1].x_displacement();
        let Some(target) = self.target(pc, len, displacement) else {
            return false;
        };
        let (left, right) = compare_operands(ins, flags, constant);
        if !self.load(X0, left) || !self.load(X1, right) {
            return false;
        }
        let taken = self.taken(pc, target);
        let next = self.pcs[pc + len];
        let slow = self.slow(pc, len);
        self.compare(flags.op(), flags.sense() != BranchSense::IfFalse, taken, next, slow, (left, right));
        true
    }

    /// Materialize only comparisons decided without invoking a user protocol. A miss runs
    /// the original comparison and keeps its rich result, which need not be a bool.
    fn value_compare(&mut self, pc: usize, len: usize, dest: usize, op: CmpOp, (left, right): (Operand, Operand)) -> bool {
        if dest * 8 > MAX_SLOT_BYTES
            || !self.load(X0, left)
            || !self.load(X1, right)
        {
            return false;
        }
        let slow = self.slow(pc, len);
        self.bool_result(dest, |this, yes, no| this.compare(op, false, no, yes, slow, (left, right)));
        true
    }

    /// Branch on the requested sense; otherwise jump to `next` or fall through to it.
    fn compare(&mut self, op: CmpOp, sense: bool, taken: Label, next: Label, slow: Label, (left, right): (Operand, Operand)) {
        if let Some(left_dynamic) = none_comparison(self.input.code, op, left, right) {
            let value = if left_dynamic { X0 } else { X1 };
            let (equal, unequal) = if (op == CmpOp::Eq) == sense { (taken, next) } else { (next, taken) };
            self.asm.put(a::cmp(X, X0, X1, Shift::Lsl, 0));
            self.asm.b_cond(Cond::Eq, equal);
            // All subclass instances use the generic heap tag. The dedicated tags
            // are exact builtins whose comparisons with None cannot call Python.
            self.asm.tag(X2, value);
            self.asm.cmp_tag(X2, HEAP_HI);
            self.asm.b_cond(Cond::Ne, unequal);
            self.asm.mov(X1, value);
            self.asm.mov(X0, TH);
            self.asm.imm(X2, u64::from(op == CmpOp::Ne));
            self.call_leaf(super::declines_none as *const ());
            self.asm.cbz(false, X, X0, slow);
            self.asm.b(Target::Label(unequal));
            return;
        }
        let cond = match op {
            CmpOp::Eq | CmpOp::Is => Cond::Eq,
            CmpOp::Ne | CmpOp::IsNot => Cond::Ne,
            CmpOp::Lt => Cond::Lt,
            CmpOp::Le => Cond::Le,
            CmpOp::Gt => Cond::Gt,
            CmpOp::Ge => Cond::Ge,
            CmpOp::In | CmpOp::NotIn => {
                self.compare_membership(op, sense, taken, slow);
                return;
            }
        };
        let cond = if !sense {
            cond.invert()
        } else {
            cond
        };
        if op.is_ordering() {
            let scalar = self.asm.label();
            let section = core::mem::replace(&mut self.asm.section, Section::Cold);
            self.asm.bind(scalar);
            self.asm.imm(X2, op as u64);
            self.call_leaf(super::compare_scalar as *const ());
            self.asm.put(a::cmp_imm(X, X0, 2, false));
            self.asm.b_cond(Cond::Eq, slow);
            self.asm.cbz(sense, X, X0, taken);
            self.asm.b(Target::Label(next));
            self.asm.section = section;
            let mixed = self.asm.label();
            let float_cond = match op {
                // Ordered-false on NaN: `<` is `mi`, `<=` `ls`, `>` `gt`, `>=` `ge`; their
                // inversions (branch when false) are true on NaN.
                CmpOp::Lt => Cond::Mi,
                CmpOp::Le => Cond::Ls,
                CmpOp::Gt => Cond::Gt,
                CmpOp::Ge => Cond::Ge,
                CmpOp::Eq => Cond::Eq,
                _ => Cond::Ne,
            };
            let float_cond = if !sense {
                float_cond.invert()
            } else {
                float_cond
            };
            self.asm.tag(X2, X0);
            let right_int = self.constant(right).is_some_and(Value::is_int);
            self.asm.cmp_tag(X2, INT_HI);
            if !right_int {
                self.asm.tag(X3, X1);
                self.asm.and_cmp_tag(X3, INT_HI);
            }
            self.asm.b_cond(Cond::Ne, mixed);
            self.asm.put(a::shift_imm(Shift::Lsl, X, X4, X0, 17));
            self.asm.put(a::cmp(X, X4, X1, Shift::Lsl, 17));
            self.asm.b_cond(cond, taken);
            self.asm.b(Target::Label(next));
            self.asm.bind(mixed);
            if !right_int && matches!(op, CmpOp::Eq | CmpOp::Ne) {
                let on_equal = (op == CmpOp::Eq) == (sense);
                let (equal, unequal) = if on_equal {
                    (taken, next)
                } else {
                    (next, taken)
                };
                self.string_equality(equal, unequal, scalar);
            }
            self.asm.load_double(X0, X2, D0, scalar);
            if right_int {
                self.asm.int_to_double(X1, D1);
            } else {
                self.asm.load_double(X1, X3, D1, scalar);
            }
            self.asm.put(Ok(a::fcmp(false, D0, Some(D1))));
            self.asm.b_cond(float_cond, taken);
            return;
        }
        self.asm.put(a::cmp(X, X0, X1, Shift::Lsl, 0));
        self.asm.b_cond(cond, taken);
    }

    /// Native JS truthiness. Only a boxed BigInt may need to inspect arbitrary digits.
    fn js_branch_truth(&mut self, pc: usize, len: usize, ins: Ins) -> bool {
        let displacement = self.input.canon[pc + 1].x_displacement();
        let Some(target) = self.target(pc, len, displacement) else {
            return false;
        };
        if !self.load(X0, Operand::R(ins.a())) {
            return false;
        }
        let taken = self.taken(pc, target);
        let next = self.pcs[pc + len];
        let (truthy, falsy) = if ins.b() == compiler::opflags::JS_BR_IF_TRUE as usize {
            (taken, next)
        } else {
            (next, taken)
        };
        self.js_truth(truthy, falsy);
        true
    }

    /// `ToBoolean` of the live JS value in X0.
    fn js_truth(&mut self, truthy: Label, falsy: Label) {
        // FALSE and TRUE differ only in the low bit. Branch directly on boolean
        // predicates; keep the full tagged-value dispatch in one GC-free leaf.
        let other = self.asm.label();
        self.asm.imm(X16, FALSE);
        self.asm.put(a::logical_reg(Logic::Eor, X, X2, X0, X16, Shift::Lsl, 0));
        self.asm.put(a::cmp_imm(X, X2, 1, false));
        self.asm.b_cond(Cond::Hi, other);
        self.asm.b_cond(Cond::Eq, truthy);
        self.asm.b(Target::Label(falsy));
        let section = core::mem::replace(&mut self.asm.section, Section::Cold);
        self.asm.bind(other);
        self.call_leaf(js::truthy as *const ());
        self.asm.cbz(true, X, X0, truthy);
        self.asm.b(Target::Label(falsy));
        self.asm.section = section;
    }

    /// `JS_BR_CMP` with register or either-sided constant operands.
    fn js_branch_compare(&mut self, pc: usize, len: usize, ins: Ins, incoming: Cached) -> bool {
        let Some(((left, right), cmp, strict, on_holds)) = JsCmp::branch(ins) else {
            return false;
        };
        let displacement = self.input.canon[pc + 1].x_displacement();
        let Some(target) = self.target(pc, len, displacement) else {
            return false;
        };
        // Fast dual-entry when the variable operand is already in X0 as a proven immediate int
        // from the preceding hot instruction (e.g. `i++` followed by `i < n`).
        let cached_cmp = match (left, self.num_const(left), right, self.num_const(right)) {
            (Operand::R(slot), None, _, Some(NumK::Int(int)))
                if incoming == Cached::Int(slot) && slot * 8 <= MAX_SLOT_BYTES =>
            {
                Some((slot, cmp, int, NumK::Int(int)))
            }
            (_, Some(NumK::Int(int)), Operand::R(slot), None)
                if incoming == Cached::Int(slot) && slot * 8 <= MAX_SLOT_BYTES =>
            {
                Some((slot, cmp.swapped(), int, NumK::Int(int)))
            }
            _ => None,
        };
        if let Some((slot, cmp_eff, int, k)) = cached_cmp {
            let fast_body = self.asm.label();
            let next = self.pcs[pc + len];
            let (yes, no) = if target <= pc {
                let back = self.asm.label();
                let labels = if on_holds { (back, next) } else { (next, back) };
                self.asm.bind(fast_body);
                self.asm.imm_one(X16, (int << 17) as u64);
                self.asm.put(a::cmp(X, X16, X0, Shift::Lsl, 17));
                // Invert the loop-exit branch so taken loop iterations fall straight into the
                // inline back-edge poll and execute one taken branch instead of two.
                self.branch_to(js_cond(cmp_eff.swapped()), labels, back);
                self.asm.bind(back);
                self.back_edge(pc, target);
                labels
            } else {
                let taken = self.pcs[target];
                let labels = if on_holds { (taken, next) } else { (next, taken) };
                self.asm.bind(fast_body);
                self.asm.imm_one(X16, (int << 17) as u64);
                self.asm.put(a::cmp(X, X16, X0, Shift::Lsl, 17));
                self.branch_to(js_cond(cmp_eff.swapped()), labels, next);
                labels
            };
            let other = match (strict, cmp_eff) {
                (true, JsCmp::Eq) => no,
                (true, _) => yes,
                _ => self.slow(pc, len),
            };
            let section = core::mem::replace(&mut self.asm.section, Section::Cold);
            self.asm.bind(self.pcs[pc]);
            self.asm.ldr(X0, BASE, slot as i64 * 8);
            self.asm.tag(X2, X0);
            self.asm.cmp_tag(X2, INT_HI);
            self.asm.b_cond(Cond::Eq, fast_body);
            self.asm.load_double(X0, X2, D0, other);
            self.asm.ldr_double(D1, k.double_bits());
            self.double_compare(cmp_eff, yes, no);
            self.asm.section = section;
            return true;
        }
        self.bind_here(pc);
        if !self.load_js((left, right), JsArith::Cmp(cmp, strict)) {
            return false;
        }
        let taken = self.taken(pc, target);
        let next = self.pcs[pc + len];
        let labels = if on_holds { (taken, next) } else { (next, taken) };
        self.js_compare((cmp, strict), labels, (left, right), (pc, len));
        true
    }

    /// Compare the original boxed operands in X0 and X1 without executing coercion.
    fn js_compare(
        &mut self,
        (cmp, strict): (JsCmp, bool),
        (yes, no): (Label, Label),
        (left, right): (Operand, Operand),
        (pc, len): (usize, usize),
    ) {
        let (equal, unequal) = if cmp == JsCmp::Eq { (yes, no) } else { (no, yes) };
        if matches!(cmp, JsCmp::Eq | JsCmp::Ne)
            && let Some((variable, constant)) = [(X0, right), (X1, left)]
                .into_iter()
                .find_map(|(r, k)| {
                    let value = self.constant(k)?.to_bits();
                    matches!(value, NONE | UNDEFINED).then_some((r, value))
                })
        {
            // Neither strict nor abstract equality against a nullish constant coerces.
            self.asm.imm(X16, constant);
            self.asm.put(a::cmp(X, variable, X16, Shift::Lsl, 0));
            self.asm.b_cond(Cond::Eq, equal);
            if !strict {
                self.asm.imm(X16, if constant == NONE { UNDEFINED } else { NONE });
                self.asm.put(a::cmp(X, variable, X16, Shift::Lsl, 0));
                self.asm.b_cond(Cond::Eq, equal);
            }
            self.asm.b(Target::Label(unequal));
            return;
        }
        match (self.num_const(left), self.num_const(right)) {
            (None, Some(k)) => return self.js_compare_number(cmp, strict, (yes, no), (X0, k), (pc, len)),
            (Some(k), None) => {
                return self.js_compare_number(cmp.swapped(), strict, (yes, no), (X1, k), (pc, len));
            }
            _ => {}
        }
        if strict
            && let Some((variable, k, string)) = [(X0, right), (X1, left)].into_iter().find_map(|(r, k)| {
                let k = self.constant(k)?;
                Some((r, k, Gc::<Str>::exact(k)?))
            })
        {
            self.string_constant_equality(variable, (k, string), (equal, unequal));
            return;
        }
        // Created before the out-of-line part, which must not fall into its code.
        let other = if strict { self.asm.label() } else { self.slow(pc, len) };
        let number = self.asm.label();
        self.number_tags();
        self.int_pair(number);
        self.asm.put(a::shift_imm(Shift::Lsl, X, X4, X0, 17));
        self.asm.put(a::cmp(X, X4, X1, Shift::Lsl, 17));
        self.branch_to(js_cond(cmp), (yes, no), self.pcs[pc + len]);
        // Floats, strings and the rest are out of line.
        let section = core::mem::replace(&mut self.asm.section, Section::Cold);
        self.asm.bind(number);
        self.asm.load_double(X0, X2, D0, other);
        self.asm.load_double(X1, X3, D1, other);
        self.double_compare(cmp, yes, no);
        // The strict cases below lay their string pair out of line themselves
        // (`string_equality`), so they start back in the hot section.
        self.asm.section = section;

        if strict {
            let leaf = self.asm.label();
            self.asm.bind(other);
            self.asm.put(a::cmp(X, X0, X1, Shift::Lsl, 0));
            self.asm.b_cond(Cond::Eq, equal);
            self.asm.put(a::cmp(X, X2, X3, Shift::Lsl, 0));
            self.asm.b_cond(Cond::Ne, unequal);
            // The tags match. String identity, unequal lengths and available unequal
            // hashes decide in mcode; wider payloads fall back to the shared comparison.
            self.string_equality(equal, unequal, leaf);
            self.asm.cmp_tag(X2, BIGINT_HI);
            self.asm.b_cond(Cond::Eq, leaf);
            self.asm.cmp_tag(X2, HEAP_HI);
            self.asm.b_cond(Cond::Ne, unequal);
            self.asm.put(a::logical_imm(Logic::And, X, X4, X0, Value::PAYLOAD_MASK));
            self.asm.mem(IntMem::Ldrb, X4, X4, HDR_KIND);
            self.asm.put(a::cmp_imm(W, X4, ObjKind::BigInt as u32, false));
            self.asm.b_cond(Cond::Ne, unequal);
            self.asm.bind(leaf);
            self.call_leaf(js::strict_eq as *const ());
            self.asm.cbz(true, X, X0, equal);
            self.asm.b(Target::Label(unequal));
        }
    }

    /// Branches on `D0 <cmp> D1`: the orderings and equality false, inequality true, on
    /// unordered operands.
    fn double_compare(&mut self, cmp: JsCmp, yes: Label, no: Label) {
        self.asm.put(Ok(a::fcmp(false, D0, Some(D1))));
        let cond = match cmp {
            JsCmp::Eq => Cond::Eq,
            JsCmp::Ne => Cond::Ne,
            JsCmp::Lt => Cond::Mi,
            JsCmp::Le => Cond::Ls,
            JsCmp::Gt => Cond::Gt,
            JsCmp::Ge => Cond::Ge,
        };
        self.asm.b_cond(cond, yes);
        self.asm.b(Target::Label(no));
    }

    /// Branches to `yes` on `cond`, else to `no`, without a branch to `fall`, the code that
    /// follows.
    fn branch_to(&mut self, cond: Cond, (yes, no): (Label, Label), fall: Label) {
        if no == fall {
            self.asm.b_cond(cond, yes);
        } else if yes == fall {
            self.asm.b_cond(cond.invert(), no);
        } else {
            self.asm.b_cond(cond, yes);
            self.asm.b(Target::Label(no));
        }
    }

    /// The numeric constant operand `operand`, unboxed at compile time.
    fn num_const(&self, operand: Operand) -> Option<NumK> {
        self.constant(operand).and_then(NumK::of)
    }

    /// [`Self::js_compare`] of the variable in `var` against the numeric constant `k`
    /// (`var <cmp> k`): only the variable is checked and unboxed. Strict equality with a
    /// number is false for every other value; the other relations may coerce, so they take
    /// the generic step.
    fn js_compare_number(
        &mut self,
        cmp: JsCmp,
        strict: bool,
        (yes, no): (Label, Label),
        (var, k): (Gpr, NumK),
        (pc, len): (usize, usize),
    ) {
        let other = match (strict, cmp) {
            (true, JsCmp::Eq) => no,
            (true, _) => yes,
            _ => self.slow(pc, len),
        };
        self.asm.tag(X2, var);
        let section = if let NumK::Int(int) = k {
            let number = self.asm.label();
            self.asm.cmp_tag(X2, INT_HI);
            self.asm.b_cond(Cond::Ne, number);
            // The flags of `k - var`: the relation with its operands exchanged.
            self.asm.imm_one(X16, (int << 17) as u64);
            self.asm.put(a::cmp(X, X16, var, Shift::Lsl, 17));
            self.branch_to(js_cond(cmp.swapped()), (yes, no), self.pcs[pc + len]);
            let section = core::mem::replace(&mut self.asm.section, Section::Cold);
            self.asm.bind(number);
            Some(section)
        } else {
            None
        };
        self.asm.load_double(var, X2, D0, other);
        self.asm.ldr_double(D1, k.double_bits());
        self.double_compare(cmp, yes, no);
        if let Some(section) = section {
            self.asm.section = section;
        }
    }

    /// Strict equality of the value in `var` with the string constant `k`: identity,
    /// another type, a different length, or a different computed hash decide inline; equal
    /// lengths of strings whose hashes cannot decide call [`js::strict_eq`]. X0 and X1 hold
    /// the operands.
    fn string_constant_equality(
        &mut self,
        var: Gpr,
        (k, string): (Value, Gc<Str>),
        (equal, unequal): (Label, Label),
    ) {
        let (length, hash) = (objects::string::len(string), objects::string::cached_hash(string));
        let leaf = self.asm.label();
        self.asm.imm_one(X16, k.to_bits());
        self.asm.put(a::cmp(X, var, X16, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Eq, equal);
        self.asm.tag(X2, var);
        self.asm.cmp_tag(X2, STR_HI);
        self.asm.b_cond(Cond::Ne, unequal);
        self.asm.put(a::logical_imm(Logic::And, X, X4, var, Value::PAYLOAD_MASK));
        self.asm.ldr(X6, X4, STR_LENGTH);
        self.asm.imm(X16, length as u64);
        self.asm.put(a::cmp(X, X6, X16, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Ne, unequal);
        if let Some(hash) = hash {
            self.asm.ldr(X8, X4, STR_HASH);
            self.asm.put(a::cmn_imm(X, X8, 1, false));
            self.asm.b_cond(Cond::Eq, leaf);
            self.asm.imm(X16, hash as u64);
            self.asm.put(a::cmp(X, X8, X16, Shift::Lsl, 0));
            self.asm.b_cond(Cond::Ne, unequal);
        }
        self.asm.bind(leaf);
        self.call_leaf(js::strict_eq as *const ());
        self.asm.cbz(true, X, X0, equal);
        self.asm.b(Target::Label(unequal));
    }

    /// Extracts both operand tags for integer checks and the mixed-number path.
    fn number_tags(&mut self) {
        self.asm.tag(X2, X0);
        self.asm.tag(X3, X1);
    }

    /// Takes `slow` unless the tags from `number_tags` are both immediate ints.
    fn int_pair(&mut self, slow: Label) {
        self.asm.cmp_tag(X2, INT_HI);
        self.asm.and_cmp_tag(X3, INT_HI);
        self.asm.b_cond(Cond::Ne, slow);
    }

    /// `JS_BINOP` and `JS_BINOP_K`: immediate ints first, then native doubles, with the
    /// interpreter handling coercions and operators without templates.
    fn js_arith(&mut self, pc: usize, len: usize, ins: Ins, incoming: Cached) -> bool {
        if let Some(operands) = super::plan::js_in_operands(ins, self.input.canon[pc + 1].bits()) {
            self.bind_here(pc);
            return self.js_in(pc, len, ins.a(), operands);
        }
        let dest = ins.a();
        let Some((op, (left, right))) = JsArith::of(ins, self.input.canon[pc + 1].bits()) else {
            return false;
        };
        let consts = (self.num_const(left), self.num_const(right));
        let doubles = matches!(consts, (Some(NumK::Double(_)), _) | (_, Some(NumK::Double(_))));
        let bitwise = matches!(
            op,
            JsArith::And | JsArith::Or | JsArith::Xor | JsArith::Shl | JsArith::Shr | JsArith::Ushr
        );
        if dest * 8 > MAX_SLOT_BYTES
            || (bitwise && (doubles || (consts.0.is_some() && consts.1.is_some())))
        {
            return false;
        }
        // Dual-entry fast paths when a variable operand is already in X0 as a proven immediate
        // int with X2 = INT_TAG from the immediately preceding hot instruction.
        match op {
            JsArith::Mod => {
                if let (Operand::R(slot), (None, Some(NumK::Int(k)))) = (left, consts)
                    && k != 0
                    && incoming == Cached::Int(slot)
                    && slot * 8 <= MAX_SLOT_BYTES
                {
                    let slow = self.slow(pc, len);
                    let (fast_body, leaf, negative_zero) =
                        (self.asm.label(), self.asm.label(), self.asm.label());
                    self.asm.bind(fast_body);
                    self.asm.sext(X4, X0);
                    self.asm.imm(X5, k as u64);
                    self.asm.put(a::data_reg(a::DataReg::Sdiv, X, X6, X4, X5));
                    self.asm.put(a::mul3(a::MulOp::Msub, X, X0, X6, X5, X4));
                    let boxed = self.asm.label();
                    self.asm.cbz(true, X, X0, boxed);
                    self.asm.tbz(true, X4, 63, negative_zero);
                    self.asm.bind(boxed);
                    self.asm.box_int(X0, X2);
                    self.asm.str(X0, BASE, dest as i64 * 8);
                    self.cached = Cached::Int(dest);
                    let section = core::mem::replace(&mut self.asm.section, Section::Cold);
                    self.asm.bind(self.pcs[pc]);
                    self.asm.ldr(X0, BASE, slot as i64 * 8);
                    self.asm.tag(X2, X0);
                    self.asm.cmp_tag(X2, INT_HI);
                    self.asm.b_cond(Cond::Eq, fast_body);
                    self.asm.bind(leaf);
                    self.load(X1, right);
                    self.call_leaf(js::remainder as *const ());
                    self.asm.imm(X16, super::MISS);
                    self.asm.put(a::cmp(X, X0, X16, Shift::Lsl, 0));
                    self.asm.b_cond(Cond::Eq, slow);
                    self.asm.str(X0, BASE, dest as i64 * 8);
                    self.asm.b(Target::Label(self.pcs[pc + len]));
                    self.asm.bind(negative_zero);
                    self.asm.imm(X0, (-0.0_f64).to_bits());
                    self.asm.str(X0, BASE, dest as i64 * 8);
                    self.asm.b(Target::Label(self.pcs[pc + len]));
                    self.asm.section = section;
                    return true;
                }
            }
            JsArith::Add | JsArith::Sub | JsArith::Mul if !doubles => {
                if let (Operand::R(slot), (None, Some(NumK::Int(_)))) = (left, consts)
                    && incoming == Cached::Int(slot)
                    && slot * 8 <= MAX_SLOT_BYTES
                {
                    let slow = if op == JsArith::Add {
                        self.concat_slow(pc, len, dest, (left, right))
                    } else {
                        self.slow(pc, len)
                    };
                    let other = self.bigint_stub(pc, len, dest, consts, slow);
                    let (number, fast_body) = (self.asm.label(), self.asm.label());
                    self.asm.bind(fast_body);
                    self.int_arith(op, consts, number);
                    self.asm.put(a::extr(X, X0, X2, X6, 17));
                    self.asm.str(X0, BASE, dest as i64 * 8);
                    self.cached = Cached::Int(dest);
                    let section = core::mem::replace(&mut self.asm.section, Section::Cold);
                    self.asm.bind(self.pcs[pc]);
                    self.asm.ldr(X0, BASE, slot as i64 * 8);
                    self.asm.tag(X2, X0);
                    self.asm.cmp_tag(X2, INT_HI);
                    self.asm.b_cond(Cond::Eq, fast_body);
                    self.asm.bind(number);
                    self.load_number(X0, X2, consts.0, D0, other);
                    self.load_number(X1, X3, consts.1, D1, other);
                    let fp = match op {
                        JsArith::Add => a::Fp2::Fadd,
                        JsArith::Sub => a::Fp2::Fsub,
                        _ => a::Fp2::Fmul,
                    };
                    self.asm.put(Ok(a::fp2(fp, D2, D0, D1)));
                    self.asm.put(a::fmov_to_gpr(X6, D2));
                    self.asm.str(X6, BASE, dest as i64 * 8);
                    self.asm.b(Target::Label(self.pcs[pc + len]));
                    self.asm.section = section;
                    return true;
                }
                if consts == (None, None)
                    && let (Operand::R(ls), Operand::R(rs)) = (left, right)
                    && ls != rs
                    && (incoming == Cached::Int(ls) || incoming == Cached::Int(rs))
                    && ls * 8 <= MAX_SLOT_BYTES
                    && rs * 8 <= MAX_SLOT_BYTES
                {
                    let slow = if op == JsArith::Add {
                        self.concat_slow(pc, len, dest, (left, right))
                    } else {
                        self.slow(pc, len)
                    };
                    let other = self.bigint_stub(pc, len, dest, consts, slow);
                    let (number, fast_arith) = (self.asm.label(), self.asm.label());
                    let fix_x3 = if incoming == Cached::Int(rs) {
                        let fix = self.asm.label();
                        self.asm.mov(X1, X0);
                        self.asm.ldr(X0, BASE, ls as i64 * 8);
                        self.asm.tag(X2, X0);
                        self.asm.cmp_tag(X2, INT_HI);
                        self.asm.b_cond(Cond::Ne, fix);
                        Some(fix)
                    } else {
                        self.asm.ldr(X1, BASE, rs as i64 * 8);
                        self.asm.tag(X3, X1);
                        self.asm.cmp_tag(X3, INT_HI);
                        self.asm.b_cond(Cond::Ne, number);
                        None
                    };
                    let int_fail = fix_x3.unwrap_or(number);
                    self.asm.bind(fast_arith);
                    self.int_arith(op, consts, int_fail);
                    self.asm.put(a::extr(X, X0, X2, X6, 17));
                    self.asm.str(X0, BASE, dest as i64 * 8);
                    self.cached = Cached::Int(dest);
                    let section = core::mem::replace(&mut self.asm.section, Section::Cold);
                    if let Some(fix) = fix_x3 {
                        self.asm.bind(fix);
                        self.asm.tag(X3, X1);
                        self.asm.b(Target::Label(number));
                    }
                    self.asm.bind(self.pcs[pc]);
                    self.asm.ldr(X0, BASE, ls as i64 * 8);
                    self.asm.ldr(X1, BASE, rs as i64 * 8);
                    self.number_tags();
                    self.int_pair(number);
                    self.asm.b(Target::Label(fast_arith));
                    self.asm.bind(number);
                    self.load_number(X0, X2, consts.0, D0, other);
                    self.load_number(X1, X3, consts.1, D1, other);
                    let fp = match op {
                        JsArith::Add => a::Fp2::Fadd,
                        JsArith::Sub => a::Fp2::Fsub,
                        _ => a::Fp2::Fmul,
                    };
                    self.asm.put(Ok(a::fp2(fp, D2, D0, D1)));
                    self.asm.put(a::fmov_to_gpr(X6, D2));
                    self.asm.str(X6, BASE, dest as i64 * 8);
                    self.asm.b(Target::Label(self.pcs[pc + len]));
                    self.asm.section = section;
                    return true;
                }
            }
            JsArith::And | JsArith::Or | JsArith::Xor | JsArith::Shl | JsArith::Shr
            | JsArith::Ushr => {
                if let (Operand::R(slot), (None, Some(NumK::Int(k)))) = (left, consts)
                    && incoming == Cached::Int(slot)
                    && slot * 8 <= MAX_SLOT_BYTES
                {
                    let slow = self.slow(pc, len);
                    let fast_body = self.asm.label();
                    self.asm.bind(fast_body);
                    let mask = u64::from(k as u32);
                    let logic = match op {
                        JsArith::And => Some(Logic::And),
                        JsArith::Or => Some(Logic::Orr),
                        JsArith::Xor => Some(Logic::Eor),
                        _ => None,
                    };
                    let identity = match op {
                        JsArith::Or | JsArith::Xor => mask == 0,
                        JsArith::And => mask == u64::from(u32::MAX),
                        _ => false,
                    };
                    match logic {
                        Some(_) if identity => {}
                        Some(logic) if a::encode_logical_imm(mask, W).is_some() => {
                            self.asm.put(a::logical_imm(logic, W, X0, X0, mask));
                        }
                        Some(logic) => {
                            self.asm.imm(X16, mask);
                            self.asm.put(a::logical_reg(logic, W, X0, X0, X16, Shift::Lsl, 0));
                        }
                        None => {
                            let shift = match op {
                                JsArith::Shl => Shift::Lsl,
                                JsArith::Shr => Shift::Asr,
                                _ => Shift::Lsr,
                            };
                            self.asm.put(a::shift_imm(shift, W, X0, X0, (k & 31) as u32));
                        }
                    }
                    if op != JsArith::Ushr {
                        self.asm.put(a::extend(a::ExtendOp::Sxtw, X, X0, X0));
                    }
                    self.asm.box_int(X0, X2);
                    self.asm.str(X0, BASE, dest as i64 * 8);
                    self.cached = Cached::Int(dest);
                    let section = core::mem::replace(&mut self.asm.section, Section::Cold);
                    self.asm.bind(self.pcs[pc]);
                    self.asm.ldr(X0, BASE, slot as i64 * 8);
                    self.asm.tag(X2, X0);
                    self.asm.cmp_tag(X2, INT_HI);
                    self.asm.b_cond(Cond::Eq, fast_body);
                    self.asm.b(Target::Label(slow));
                    self.asm.section = section;
                    return true;
                }
            }
            _ => {}
        }
        self.bind_here(pc);
        if !self.load_js((left, right), op) {
            return false;
        }
        let result = match op {
            JsArith::Cmp(cmp, strict) => {
                self.bool_result(dest, |this, yes, no| {
                    this.js_compare((cmp, strict), (yes, no), (left, right), (pc, len));
                });
                return true;
            }
            JsArith::Mod => {
                let slow = self.slow(pc, len);
                if let (None, Some(NumK::Int(k))) = consts
                    && k != 0
                {
                    self.int_remainder(pc, len, dest, k, right, slow);
                    return true;
                } else {
                    self.call_leaf(js::remainder as *const ());
                    self.asm.imm(X16, super::MISS);
                    self.asm.put(a::cmp(X, X0, X16, Shift::Lsl, 0));
                    self.asm.b_cond(Cond::Eq, slow);
                }
                X0
            }
            JsArith::Add | JsArith::Sub | JsArith::Mul | JsArith::Div => {
                let slow = if op == JsArith::Add {
                    self.concat_slow(pc, len, dest, (left, right))
                } else {
                    self.slow(pc, len)
                };
                let int_path = op != JsArith::Div && !doubles && (consts.0.is_none() || consts.1.is_none());
                // Emitted out of line before the number path, which must not fall into it.
                let other = self.bigint_stub(pc, len, dest, consts, slow);
                let number = self.asm.label();
                let section = int_path.then(|| {
                    let tag = self.int_checks(consts, number);
                    self.int_arith(op, consts, number);
                    self.asm.put(a::extr(X, X0, tag, X6, 17));
                    self.asm.str(X0, BASE, dest as i64 * 8);
                    self.cached = if tag == X2 { Cached::Int(dest) } else { Cached::Value(dest) };
                    core::mem::replace(&mut self.asm.section, Section::Cold)
                });
                self.asm.bind(number);
                if !int_path {
                    self.variable_tags(consts);
                }
                self.load_number(X0, X2, consts.0, D0, other);
                self.load_number(X1, X3, consts.1, D1, other);
                let fp = match op {
                    JsArith::Add => a::Fp2::Fadd,
                    JsArith::Sub => a::Fp2::Fsub,
                    JsArith::Mul => a::Fp2::Fmul,
                    _ => a::Fp2::Fdiv,
                };
                // Inputs and the architecture's default invalid NaN have canonical payloads.
                self.asm.put(Ok(a::fp2(fp, D2, D0, D1)));
                self.asm.put(a::fmov_to_gpr(X6, D2));
                self.asm.str(X6, BASE, dest as i64 * 8);
                if let Some(section) = section {
                    self.asm.b(Target::Label(self.pcs[pc + len]));
                    self.asm.section = section;
                }
                return true;
            }
            JsArith::And | JsArith::Or | JsArith::Xor | JsArith::Shl | JsArith::Shr
            | JsArith::Ushr => {
                let slow = self.slow(pc, len);
                let other = if op == JsArith::Ushr { slow } else { self.bigint_stub(pc, len, dest, consts, slow) };
                let tag = self.int_checks(consts, other);
                if let Some(NumK::Int(k)) = consts.1 {
                    // ToInt32 of an immediate int is its low 32 bits; shift counts are mod 32.
                    let mask = u64::from(k as u32);
                    let logic = match op {
                        JsArith::And => Some(Logic::And),
                        JsArith::Or => Some(Logic::Orr),
                        JsArith::Xor => Some(Logic::Eor),
                        _ => None,
                    };
                    let identity = match op {
                        JsArith::Or | JsArith::Xor => mask == 0,
                        JsArith::And => mask == u64::from(u32::MAX),
                        _ => false,
                    };
                    match logic {
                        // `x | 0`, `x ^ 0` and `x & -1` are ToInt32 alone.
                        Some(_) if identity => {}
                        Some(logic) if a::encode_logical_imm(mask, W).is_some() => {
                            self.asm.put(a::logical_imm(logic, W, X0, X0, mask));
                        }
                        Some(logic) => {
                            self.asm.imm(X16, mask);
                            self.asm.put(a::logical_reg(logic, W, X0, X0, X16, Shift::Lsl, 0));
                        }
                        None => {
                            let shift = match op {
                                JsArith::Shl => Shift::Lsl,
                                JsArith::Shr => Shift::Asr,
                                _ => Shift::Lsr,
                            };
                            self.asm.put(a::shift_imm(shift, W, X0, X0, (k & 31) as u32));
                        }
                    }
                } else {
                    let word = match op {
                        JsArith::And => a::logical_reg(Logic::And, W, X0, X0, X1, Shift::Lsl, 0),
                        JsArith::Or => a::logical_reg(Logic::Orr, W, X0, X0, X1, Shift::Lsl, 0),
                        JsArith::Xor => a::logical_reg(Logic::Eor, W, X0, X0, X1, Shift::Lsl, 0),
                        JsArith::Shl => a::data_reg(a::DataReg::Lsl, W, X0, X0, X1),
                        JsArith::Shr => a::data_reg(a::DataReg::Asr, W, X0, X0, X1),
                        _ => a::data_reg(a::DataReg::Lsr, W, X0, X0, X1),
                    };
                    self.asm.put(word);
                }
                if op != JsArith::Ushr {
                    self.asm.put(a::extend(a::ExtendOp::Sxtw, X, X0, X0));
                }
                self.asm.box_int(X0, tag);
                self.cached = if tag == X2 { Cached::Int(dest) } else { Cached::Value(dest) };
                X0
            }
        };
        self.asm.str(result, BASE, dest as i64 * 8);
        true
    }

    /// `key in object` for an in-bounds dense Array index, or for a string key with a cached hash and
    /// an exact dict without property metadata, whose `[[Prototype]]` is `Object.prototype`
    /// (`js_cache::has_property`): the probes of the dict's key table (a literal's template's)
    /// and then of `Object.prototype`'s; a probe they do not settle asks [`js::has_in`] (no
    /// call, no allocation, so nothing is published); anything else, a `TypeError` included,
    /// takes the generic step.
    fn js_in(&mut self, pc: usize, len: usize, dest: usize, (key, object): (Operand, Operand)) -> bool {
        use objects::dict::{MODE_DETACHED, MODE_INLINE, MODE_METADATA};
        if dest * 8 > MAX_SLOT_BYTES || !self.load(X3, key) || !self.load(X2, object) {
            return false;
        }
        let slow = self.slow(pc, len);
        let [leaf, own, proto, yes, no, store, array] = [(); 7].map(|()| self.asm.label());
        self.asm.tag(X6, X2);
        self.asm.tag(X7, X3);
        self.asm.cmp_tag(X6, DICT_HI);
        self.asm.and_cmp_tag(X7, STR_HI);
        self.asm.b_cond(Cond::Ne, array);
        self.asm.put(a::logical_imm(Logic::And, X, X5, X3, Value::PAYLOAD_MASK));
        self.asm.ldr(X4, X5, STR_HASH);
        self.asm.put(a::cmn_imm(X, X4, 1, false));
        self.asm.b_cond(Cond::Eq, leaf);
        self.asm.put(a::logical_imm(Logic::And, X, X5, X2, Value::PAYLOAD_MASK));
        self.asm.mem(IntMem::Ldrb, X6, X5, DICT_MODE);
        self.asm.tbz(true, X6, MODE_METADATA.trailing_zeros(), leaf);
        self.asm.imm(X16, u64::from(MODE_INLINE | MODE_DETACHED));
        self.asm.put(a::logical_reg(Logic::And, W, X6, X6, X16, Shift::Lsl, 0));
        self.asm.put(a::cmp_imm(W, X6, u32::from(MODE_INLINE), false));
        self.asm.b_cond(Cond::Ne, own);
        // A literal's keys are its frozen template's.
        self.asm.ldr(X5, X5, TABLE_BASE);
        self.asm.put(a::logical_imm(Logic::And, X, X5, X5, Value::PAYLOAD_MASK));
        self.asm.bind(own);
        self.asm.js_str_probe(yes, proto, leaf);
        // The global object can also have names not loaded yet.
        self.asm.bind(proto);
        self.asm.ldr(X7, SHARED, SHARED_JS_IN + 8);
        self.asm.put(a::cmp(X, X2, X7, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Eq, leaf);
        self.asm.ldr(X5, SHARED, SHARED_JS_IN);
        self.asm.cbz(false, X, X5, leaf);
        self.asm.js_str_probe(yes, no, leaf);
        // A dense own slot is present regardless of any prototype overrides.
        self.asm.bind(array);
        self.asm.guard_js_array_index(false, slow);
        self.asm.bind(yes);
        self.asm.imm(X0, TRUE);
        self.asm.b(Target::Label(store));
        self.asm.bind(no);
        self.asm.imm(X0, FALSE);
        self.asm.b(Target::Label(store));
        self.asm.bind(leaf);
        self.asm.mov(X0, TH);
        self.asm.mov(X1, X3);
        self.asm.mov(X3, SHARED);
        self.call_leaf(js::has_in as *const ());
        self.asm.imm(X16, super::MISS);
        self.asm.put(a::cmp(X, X0, X16, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Eq, slow);
        self.asm.bind(store);
        self.asm.str(X0, BASE, dest as i64 * 8);
        true
    }

    /// The slow path of JS `+` (out of line): a string operand joins the other through
    /// [`js::concat`] with the instruction published, storing `R[dest]`; operands it
    /// declines (no string, or an object to convert) take the generic step.
    fn concat_slow(&mut self, pc: usize, len: usize, dest: usize, (left, right): (Operand, Operand)) -> Label {
        let slow = self.slow(pc, len);
        let label = self.asm.label();
        let section = core::mem::replace(&mut self.asm.section, Section::Cold);
        self.asm.bind(label);
        let loaded = self.load(X1, left) && self.load(X2, right);
        debug_assert!(loaded, "js_arith loaded both operands");
        self.shared_cold(pc, len, dest, Cold::Concat, slow);
        self.asm.section = section;
        label
    }

    /// Loads the operands of a JS template into X0 and X1, except a lone numeric constant
    /// that the template of `op` only uses as an immediate or pool operand
    /// ([`Self::js_compare_number`], [`Self::int_arith`], [`Self::load_number`]).
    fn load_js(&mut self, (left, right): (Operand, Operand), op: JsArith) -> bool {
        let (kl, kr) = (self.num_const(left), self.num_const(right));
        let lone = kl.is_some() != kr.is_some();
        for (rd, operand, k) in [(X0, left, kl), (X1, right, kr)] {
            let immediate = lone
                && match (op, k) {
                    (_, None) => false,
                    // A count, mask or divisor on the right is an immediate operand.
                    (JsArith::And | JsArith::Or | JsArith::Xor | JsArith::Shl | JsArith::Shr | JsArith::Ushr, Some(NumK::Int(_))) => {
                        rd == X1
                    }
                    (JsArith::Mod, Some(NumK::Int(k))) => rd == X1 && k != 0,
                    (JsArith::Cmp(..) | JsArith::Add | JsArith::Sub | JsArith::Mul | JsArith::Div, Some(_)) => true,
                    _ => false,
                };
            if !immediate && !self.load(rd, operand) {
                return false;
            }
        }
        true
    }

    /// The tags of the variable (non-constant) operands: X2 for X0, X3 for X1.
    fn variable_tags(&mut self, consts: (Option<NumK>, Option<NumK>)) {
        if consts.0.is_none() {
            self.asm.tag(X2, X0);
        }
        if consts.1.is_none() {
            self.asm.tag(X3, X1);
        }
    }

    /// Takes `slow` unless the variable operands are immediate ints (constants are known);
    /// returns the register holding the tag of one of them (for boxing a result).
    fn int_checks(&mut self, consts: (Option<NumK>, Option<NumK>), slow: Label) -> Gpr {
        self.variable_tags(consts);
        match consts {
            (None, None) => {
                self.int_pair(slow);
                X2
            }
            (None, _) => {
                self.asm.cmp_tag(X2, INT_HI);
                self.asm.b_cond(Cond::Ne, slow);
                X2
            }
            _ => {
                self.asm.cmp_tag(X3, INT_HI);
                self.asm.b_cond(Cond::Ne, slow);
                X3
            }
        }
    }

    /// The int path of `JS_BINOP` `Add`/`Sub`/`Mul` on checked operands (at most one an
    /// immediate-int constant): X6 = the result shifted left 17 (V4); overflow and a `-0`
    /// product go to `number`. X0 and X1 are kept.
    fn int_arith(&mut self, op: JsArith, consts: (Option<NumK>, Option<NumK>), number: Label) {
        let var = if consts.0.is_none() { X0 } else { X1 };
        match (op, consts) {
            (JsArith::Mul, (None, None)) => {
                self.asm.put(a::shift_imm(Shift::Lsl, X, X4, X0, 17));
                // A signed payload fits 47 bits iff its shifted product fits 64.
                self.asm.sext(X5, X1);
                self.mul_checked(number);
                // A zero product with a negative factor is `-0`, a float.
                let nonzero = self.asm.label();
                self.asm.cbz(true, X, X6, nonzero);
                self.asm.put(a::logical_reg(Logic::Orr, X, X7, X4, X5, Shift::Lsl, 0));
                self.asm.tbz(true, X7, 63, number);
                self.asm.bind(nonzero);
            }
            (JsArith::Mul, (None, Some(NumK::Int(k))) | (Some(NumK::Int(k)), None)) => {
                self.asm.put(a::shift_imm(Shift::Lsl, X, X4, var, 17));
                self.asm.imm_one(X5, k as u64);
                self.mul_checked(number);
                if k <= 0 {
                    // Zero times a negative factor (or a negative times zero) is `-0`.
                    let nonzero = self.asm.label();
                    self.asm.cbz(true, X, X6, nonzero);
                    if k == 0 {
                        self.asm.tbz(true, X4, 63, number);
                    } else {
                        self.asm.b(Target::Label(number));
                    }
                    self.asm.bind(nonzero);
                }
            }
            (JsArith::Sub, (Some(NumK::Int(k)), None)) => {
                self.asm.imm_one(X16, (k << 17) as u64);
                self.asm.put(a::add_shifted(AddSub::Subs, X, X6, X16, X1, Shift::Lsl, 17));
                self.asm.b_cond(Cond::Vs, number);
            }
            (JsArith::Add | JsArith::Sub, (None, Some(NumK::Int(k))) | (Some(NumK::Int(k)), None)) => {
                self.asm.put(a::shift_imm(Shift::Lsl, X, X4, var, 17));
                let negative = (op == JsArith::Sub) != (k < 0);
                let alu = if negative { AddSub::Subs } else { AddSub::Adds };
                let magnitude = k.unsigned_abs() << 5;
                if magnitude < 1 << 12 {
                    // k << 17 is (k << 5) << 12.
                    self.asm.put(a::add_imm(alu, X, X6, X4, magnitude as u32, true));
                } else {
                    self.asm.imm_one(X16, (k << 17) as u64);
                    let alu = if op == JsArith::Add { AddSub::Adds } else { AddSub::Subs };
                    self.asm.put(a::add_shifted(alu, X, X6, X4, X16, Shift::Lsl, 0));
                }
                self.asm.b_cond(Cond::Vs, number);
            }
            _ => {
                self.asm.put(a::shift_imm(Shift::Lsl, X, X4, X0, 17));
                let alu = if op == JsArith::Add { AddSub::Adds } else { AddSub::Subs };
                self.asm.put(a::add_shifted(alu, X, X6, X4, X1, Shift::Lsl, 17));
                self.asm.b_cond(Cond::Vs, number);
            }
        }
    }

    /// X6 = X4 * X5 (a payload shifted left 17 times a payload), to `overflow` unless the
    /// product fits 64 bits; leaves the high half in X7.
    fn mul_checked(&mut self, overflow: Label) {
        self.asm.put(a::mul(X, X6, X4, X5));
        self.asm.put(a::mulh(true, X7, X4, X5));
        self.asm.put(a::cmp(X, X7, X6, Shift::Asr, 63));
        self.asm.b_cond(Cond::Ne, overflow);
    }

    /// `R[dest] = X0 % k` for an immediate int dividend (else the shared leaf on X0 and `right`,
    /// the constant `k`, in X1, then `slow`) and a nonzero immediate-int constant `k`. A zero
    /// remainder of a negative dividend is `-0`. Leaves `X0` = boxed int and `X2` = `INT_TAG` on
    /// hot fall-through.
    fn int_remainder(
        &mut self,
        pc: usize,
        len: usize,
        dest: usize,
        k: i64,
        right: Operand,
        slow: Label,
    ) {
        let (leaf, negative_zero) = (self.asm.label(), self.asm.label());
        self.asm.tag(X2, X0);
        self.asm.cmp_tag(X2, INT_HI);
        self.asm.b_cond(Cond::Ne, leaf);
        self.asm.sext(X4, X0);
        self.asm.imm(X5, k as u64);
        self.asm.put(a::data_reg(a::DataReg::Sdiv, X, X6, X4, X5));
        self.asm.put(a::mul3(a::MulOp::Msub, X, X0, X6, X5, X4));
        let boxed = self.asm.label();
        self.asm.cbz(true, X, X0, boxed);
        self.asm.tbz(true, X4, 63, negative_zero);
        self.asm.bind(boxed);
        self.asm.box_int(X0, X2);
        self.asm.str(X0, BASE, dest as i64 * 8);
        self.cached = Cached::Int(dest);
        let section = core::mem::replace(&mut self.asm.section, Section::Cold);
        self.asm.bind(negative_zero);
        self.asm.imm(X0, (-0.0_f64).to_bits());
        self.asm.str(X0, BASE, dest as i64 * 8);
        self.asm.b(Target::Label(self.pcs[pc + len]));
        self.asm.bind(leaf);
        self.load(X1, right);
        self.call_leaf(js::remainder as *const ());
        self.asm.imm(X16, super::MISS);
        self.asm.put(a::cmp(X, X0, X16, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Eq, slow);
        self.asm.str(X0, BASE, dest as i64 * 8);
        self.asm.b(Target::Label(self.pcs[pc + len]));
        self.asm.section = section;
    }

    /// `double` = the number in `value` (tag in `tag`), or the constant `k` from the pool.
    fn load_number(&mut self, value: Gpr, tag: Gpr, k: Option<NumK>, double: Fpr, slow: Label) {
        match k {
            Some(k) => self.asm.ldr_double(double, k.double_bits()),
            None => self.asm.load_double(value, tag, double, slow),
        }
    }

    /// The call of the shared slow path `cold` for the instruction at `pc` (`len` words) with
    /// destination `dest`, its operands in place, then the continuation its status asks for:
    /// the next instruction, `slow`, or the interpreter after the instruction.
    fn shared_cold(&mut self, pc: usize, len: usize, dest: usize, cold: Cold, slow: Label) {
        self.asm.add_const(X17, KBASE, self.delta(pc));
        self.asm.imm(X5, dest as u64 * 8);
        self.asm.branch(a::bl(0), Target::Far(Far::Cold(cold)));
        self.asm.cbz(false, X, X16, self.pcs[pc + len]);
        self.asm.put(a::cmp_imm(X, X16, 1, false));
        self.asm.b_cond(Cond::Eq, slow);
        self.asm.add_const(X0, KBASE, self.delta(pc + len));
        self.asm.b(Target::Label(self.to_continue));
    }

    /// The cold path of a `JS_BINOP` whose operands in X0 and X1 (tags X2, X3) are not both
    /// numbers: two `OBJ` operands go to [`js::bigint_binop`] with the instruction published
    /// (a JS `BigInt` result, a raise, or `slow` when they are no `BigInt`s); anything else, and
    /// any numeric constant operand, takes `slow`.
    fn bigint_stub(&mut self, pc: usize, len: usize, dest: usize, consts: (Option<NumK>, Option<NumK>), slow: Label) -> Label {
        if consts != (None, None) {
            return slow;
        }
        let op = self.input.canon[pc + 1].bits() & !compiler::opflags::JS_BINOP_K_LEFT;
        let label = self.asm.label();
        let section = core::mem::replace(&mut self.asm.section, Section::Cold);
        self.asm.bind(label);
        self.asm.imm(X4, u64::from(op));
        self.shared_cold(pc, len, dest, Cold::Bigint, slow);
        self.asm.section = section;
        label
    }

    fn bool_result(&mut self, dest: usize, emit: impl FnOnce(&mut Self, Label, Label)) {
        let (yes, no, store) = (self.asm.label(), self.asm.label(), self.asm.label());
        emit(self, yes, no);
        self.asm.bind(yes);
        self.asm.imm(X0, TRUE);
        self.asm.b(Target::Label(store));
        self.asm.bind(no);
        self.asm.imm(X0, FALSE);
        self.asm.bind(store);
        self.asm.str(X0, BASE, dest as i64 * 8);
    }

    /// `SLOPPY_THIS` updates its source slot only when it needs conversion. The common
    /// `List`/`Dict` tags share one high halfword, so no complete load or store is needed.
    fn sloppy_this(&mut self, pc: usize, len: usize, slot: usize) {
        let slow = self.slow(pc, len);
        let (other, generic, done) = (self.asm.label(), self.asm.label(), self.pcs[pc + len]);
        self.asm.mem(IntMem::LdrshW, X2, BASE, slot as i64 * 8 + 6);
        self.asm.put(a::cmn_imm(W, X2, (0x1_0000 - (LIST_HI >> 1)) as u32, false));
        self.asm.b_cond(Cond::Ne, other);

        let section = core::mem::replace(&mut self.asm.section, Section::Cold);
        self.asm.bind(other);
        self.asm.ldr(X0, BASE, slot as i64 * 8);
        self.asm.tag(X2, X0);
        self.asm.cmp_tag(X2, STR_HI);
        self.asm.b_cond(Cond::Ls, generic);
        self.asm.cmp_tag(X2, BIGINT_HI);
        self.asm.b_cond(Cond::Ne, done);
        self.asm.b(Target::Label(slow));

        self.asm.bind(generic);
        self.asm.cmp_tag(X2, HEAP_HI);
        self.asm.b_cond(Cond::Ne, slow);
        self.asm.put(a::logical_imm(Logic::And, X, X0, X0, Value::PAYLOAD_MASK));
        self.asm.mem(IntMem::Ldrb, X2, X0, abi::GcHeader::KIND_OFFSET as i64);
        self.asm.put(a::cmp_imm(W, X2, abi::ObjKind::BigInt as u32, false));
        self.asm.b_cond(Cond::Eq, slow);
        self.asm.put(a::cmp_imm(W, X2, abi::ObjKind::Native as u32, false));
        self.asm.b_cond(Cond::Ne, done);
        self.asm.b(Target::Label(slow));
        self.asm.section = section;
    }

    /// Primitive unary operations. Conversions that may allocate or call out run cold.
    fn js_unary(&mut self, pc: usize, len: usize, ins: Ins, incoming: Cached) -> bool {
        use compiler::opflags::{JS_UNARY_BOOL, JS_UNARY_NOT};
        if ins.a() * 8 > MAX_SLOT_BYTES {
            return false;
        }
        let op = ins.c() as u32;
        let inc = op == compiler::opflags::JS_UNARY_INC;
        if (inc || op == compiler::opflags::JS_UNARY_DEC)
            && incoming == Cached::Int(ins.b())
            && ins.b() * 8 <= MAX_SLOT_BYTES
            && let Some(leaf) = js::unary(op)
        {
            let slow = self.slow(pc, len);
            let (fast_body, other) = (self.asm.label(), self.asm.label());
            self.asm.bind(fast_body);
            self.asm.put(a::shift_imm(Shift::Lsl, X, X4, X0, 17));
            // 1 << 17 is 32 << 12.
            let alu = if inc { AddSub::Adds } else { AddSub::Subs };
            self.asm.put(a::add_imm(alu, X, X4, X4, 32, true));
            self.asm.b_cond(Cond::Vs, other);
            self.asm.put(a::extr(X, X0, X2, X4, 17));
            self.asm.str(X0, BASE, ins.a() as i64 * 8);
            self.cached = Cached::Int(ins.a());
            let section = core::mem::replace(&mut self.asm.section, Section::Cold);
            self.asm.bind(self.pcs[pc]);
            self.asm.ldr(X0, BASE, ins.b() as i64 * 8);
            self.asm.tag(X2, X0);
            self.asm.cmp_tag(X2, INT_HI);
            self.asm.b_cond(Cond::Eq, fast_body);
            self.asm.bind(other);
            self.call_leaf(leaf);
            self.asm.imm(X16, super::MISS);
            self.asm.put(a::cmp(X, X0, X16, Shift::Lsl, 0));
            self.asm.b_cond(Cond::Eq, slow);
            self.asm.str(X0, BASE, ins.a() as i64 * 8);
            self.asm.b(Target::Label(self.pcs[pc + len]));
            self.asm.section = section;
            return true;
        }
        self.bind_here(pc);
        if op == compiler::opflags::JS_UNARY_SLOPPY_THIS {
            self.sloppy_this(pc, len, ins.b());
            return true;
        }
        if !self.load(X0, Operand::R(ins.b())) {
            return false;
        }
        if matches!(op, JS_UNARY_BOOL | JS_UNARY_NOT) {
            self.bool_result(ins.a(), |this, yes, no| {
                let (truthy, falsy) = if op == JS_UNARY_BOOL { (yes, no) } else { (no, yes) };
                this.js_truth(truthy, falsy);
            });
        } else {
            if op == compiler::opflags::JS_UNARY_TYPEOF {
                let (cold, done) = (self.asm.label(), self.asm.label());
                self.asm.tag(X3, X0);
                // Tagged words wrap to their kind number, floats select 0 (including
                // the canonical negative NaN, which wraps to 0 itself).
                self.asm.put(a::add_imm(AddSub::Adds, X, X3, X3, tag_distance(TAG_BASE), false));
                self.asm.put(a::cond_select(CondSel::Csel, X, X3, X3, Gpr::ZR, Cond::Hs));
                self.asm.add_const(X4, SHARED, core::mem::offset_of!(Shared, typeof_words) as i64);
                self.asm.put(a::ldst(IntMem::LdrX, X3, Addr::Index(X4, X3, IndexExt::Lsl, true)));
                self.asm.cbz(false, X, X3, cold);
                self.asm.bind(done);
                self.asm.str(X3, BASE, ins.a() as i64 * 8);
                let slow = self.slow(pc, len);
                let section = core::mem::replace(&mut self.asm.section, Section::Cold);
                self.asm.bind(cold);
                self.asm.mov(X1, TH);
                self.asm.mov(X2, SHARED);
                self.call_leaf(js::typeof_value as *const ());
                self.asm.imm(X16, super::MISS);
                self.asm.put(a::cmp(X, X0, X16, Shift::Lsl, 0));
                self.asm.b_cond(Cond::Eq, slow);
                self.asm.mov(X3, X0);
                self.asm.b(Target::Label(done));
                self.asm.section = section;
                return true;
            }
            let leaf = if op == compiler::opflags::JS_UNARY_TOSTRING {
                // A string is itself; an int's digits are a published call; the rest take
                // the generic step.
                let (slow, digits) = (self.slow(pc, len), self.asm.label());
                self.asm.tag(X2, X0);
                self.asm.cmp_tag(X2, STR_HI);
                self.asm.b_cond(Cond::Ne, digits);
                self.asm.str(X0, BASE, ins.a() as i64 * 8);
                let section = core::mem::replace(&mut self.asm.section, Section::Cold);
                self.asm.bind(digits);
                self.asm.cmp_tag(X2, INT_HI);
                self.asm.b_cond(Cond::Ne, slow);
                let helper: unsafe extern "C" fn(*mut Thread, Value) -> u64 = js::int_to_string;
                self.call_published(pc, len, helper as usize, &[Arg::Reg(X0)], Some(ins.a()), true);
                self.asm.b(Target::Label(self.pcs[pc + len]));
                self.asm.section = section;
                return true;
            } else if let Some(leaf) = js::unary(op) {
                leaf
            } else {
                return false;
            };
            let slow = self.slow(pc, len);
            let section = if inc || op == compiler::opflags::JS_UNARY_DEC {
                // Immediate ints inline (V4 overflow check); floats, overflow and the rest
                // call the leaf.
                let other = self.asm.label();
                self.asm.tag(X2, X0);
                self.asm.cmp_tag(X2, INT_HI);
                self.asm.b_cond(Cond::Ne, other);
                self.asm.put(a::shift_imm(Shift::Lsl, X, X4, X0, 17));
                // 1 << 17 is 32 << 12.
                let alu = if inc { AddSub::Adds } else { AddSub::Subs };
                self.asm.put(a::add_imm(alu, X, X4, X4, 32, true));
                self.asm.b_cond(Cond::Vs, other);
                self.asm.put(a::extr(X, X0, X2, X4, 17));
                self.asm.str(X0, BASE, ins.a() as i64 * 8);
                self.cached = Cached::Int(ins.a());
                let section = core::mem::replace(&mut self.asm.section, Section::Cold);
                self.asm.bind(other);
                Some(section)
            } else {
                None
            };
            self.call_leaf(leaf);
            self.asm.imm(X16, super::MISS);
            self.asm.put(a::cmp(X, X0, X16, Shift::Lsl, 0));
            self.asm.b_cond(Cond::Eq, slow);
            self.asm.str(X0, BASE, ins.a() as i64 * 8);
            if let Some(section) = section {
                self.asm.b(Target::Label(self.pcs[pc + len]));
                self.asm.section = section;
            }
        }
        true
    }

    /// Cache hits preserve the interpreter's shape/prototype and barriers. Any miss runs
    /// the original (not-yet-executed) operation in the cold path.
    fn cached_access(&mut self, pc: usize, len: usize, ins: Ins, op: Op) -> bool {
        if let Some((version, hit)) = super::plan::js_instance_hit(self.input, ins, op) {
            if op == Op::JS_SET_PROP && let Hit::Inline(index) = hit {
                return self.store_inline_attr(pc, len, ins, version, index);
            }
            let method = op == Op::JS_LOAD_METHOD;
            if (ins.a() + 2 * usize::from(method)) * 8 > MAX_SLOT_BYTES { return false; }
            let slow = self.ic_slow(pc, len);
            let done = self.asm.label();
            if !self.attr_chain(ins.b(), &[(version, hit)], slow, done) { return false; }
            self.asm.bind(done);
            self.asm.str(X6, BASE, ins.a() as i64 * 8);
            if method { self.asm.str(X0, BASE, (ins.a() as i64 + 2) * 8); }
            return true;
        }
        let Some(plan) = AccessPlan::of(self.input, pc, ins, op) else {
            return false;
        };
        if plan.dest.is_some_and(|slot| slot * 8 > MAX_SLOT_BYTES)
            || !self.load(X2, Operand::R(ins.b()))
        {
            return false;
        }
        match plan.arg {
            Some(AccessArg::Slot(slot)) => {
                if !self.load(X3, Operand::R(slot)) {
                    return false;
                }
            }
            Some(AccessArg::Address(slot)) => {
                if slot * 8 > MAX_SLOT_BYTES {
                    return false;
                }
                self.asm.add_const(X3, BASE, slot as i64 * 8);
            }
            None => {}
        }
        if plan.value.is_some_and(|slot| !self.load(X4, Operand::R(slot))) {
            return false;
        }
        let slow = self.slow(pc, len);
        let hint = InlineJs::of(self.input, pc, ins, op);
        // Only the shared-table probe reads the site on a hit; the others load it on a miss.
        let site_first = hint.is_none_or(|hint| matches!(hint, InlineJs::Table));
        if site_first { self.asm.imm(X1, plan.site as u64); }
        let mut section = None;
        if let Some(hint) = hint {
            let (miss, hit) = (self.asm.label(), self.asm.label());
            match hint {
                InlineJs::Dense => self.asm.js_array_slot(op == Op::JS_SET_ELEM, miss),
                InlineJs::TypedNumber(hint) => self.asm.js_typed_number(hint, op == Op::JS_SET_ELEM, miss),
                InlineJs::TypedMember(member) => self.asm.js_typed_member(member, op == Op::JS_LOAD_METHOD, miss),
                InlineJs::ArrayMember(member) => self.asm.js_array_member(member, op == Op::JS_LOAD_METHOD, miss),
                InlineJs::Length(array) => {
                    self.asm.tag(X6, X2);
                    self.asm.cmp_tag(X6, if array { LIST_HI } else { STR_HI });
                    self.asm.b_cond(Cond::Ne, miss);
                    self.asm.put(a::logical_imm(Logic::And, X, X5, X2, Value::PAYLOAD_MASK));
                    if array {
                        self.asm.ldr(X0, X5, LIST_LEN);
                    } else {
                        // A string with an astral code point counts it twice.
                        self.asm.mem(IntMem::LdrW, X6, X5, STR_UTF16_BACK);
                        self.asm.cbz(true, W, X6, miss);
                        self.asm.ldr(X0, X5, STR_LENGTH);
                    }
                    // A length is far below 2**46: the immediate int's tag on top.
                    self.asm.box_native_int(X0);
                }
                InlineJs::StringIndex => {
                    // `string::char_at` of a one-byte string; a negative index is out of
                    // range as an unsigned payload.
                    self.asm.tag(X6, X2);
                    self.asm.tag(X7, X3);
                    self.asm.cmp_tag(X6, STR_HI);
                    self.asm.and_cmp_tag(X7, INT_HI);
                    self.asm.b_cond(Cond::Ne, miss);
                    self.asm.put(a::logical_imm(Logic::And, X, X5, X2, Value::PAYLOAD_MASK));
                    self.asm.mem(IntMem::LdrW, X9, X5, STR_STATE);
                    self.asm.put(a::tst_imm(W, X9, u64::from(Str::PREFIX_FLAG)));
                    self.asm.b_cond(Cond::Ne, miss);
                    self.asm.put(a::logical_imm(Logic::And, W, X9, X9, 7));
                    self.asm.put(a::cmp_imm(W, X9, 1, false));
                    self.asm.b_cond(Cond::Hi, miss);
                    self.asm.put(a::logical_imm(Logic::And, X, X6, X3, Value::PAYLOAD_MASK));
                    self.asm.ldr(X7, X5, STR_LENGTH);
                    self.asm.put(a::cmp(X, X6, X7, Shift::Lsl, 0));
                    self.asm.b_cond(Cond::Hs, miss);
                    self.asm.add_const(X8, X5, STR_DATA);
                    self.asm.put(a::ldst(IntMem::Ldrb, X8, Addr::Index(X8, X6, IndexExt::Lsl, false)));
                    self.asm.add_const(X9, INTERP, INTERP_LATIN1);
                    self.asm.put(a::ldst(IntMem::LdrX, X0, Addr::Index(X9, X8, IndexExt::Lsl, true)));
                    self.asm.imm(X16, UNBOUND);
                    self.asm.put(a::cmp(X, X0, X16, Shift::Lsl, 0));
                    self.asm.b_cond(Cond::Eq, miss);
                }
                InlineJs::Literal(hint) => {
                    self.asm.js_literal_entry(X2, X3, hint, miss);
                    self.asm.mem(IntMem::Ldrb, X7, X5, DICT_MODE);
                    self.asm.js_values_base(X7, X7, u32::from(objects::dict::MODE_BUFFERED_VALUES));
                    let at = Addr::Index(X7, X6, IndexExt::Lsl, false);
                    if op == Op::JS_SET_ELEM {
                        self.asm.guard_element_store(X5, X4, miss);
                        self.asm.tag(X8, X4);
                        self.asm.cmp_tag(X8, HEAP_HI);
                        self.asm.b_cond(Cond::Eq, miss);
                        self.asm.put(a::ldst(IntMem::StrX, X4, at));
                    } else {
                        self.asm.put(a::ldst(IntMem::LdrX, X0, at));
                    }
                }
                InlineJs::Shape(shape, index) => {
                    self.asm.tag(X6, X2);
                    self.asm.cmp_tag(X6, DICT_HI);
                    self.asm.b_cond(Cond::Ne, miss);
                    self.asm.put(a::logical_imm(Logic::And, X, X5, X2, Value::PAYLOAD_MASK));
                    self.asm.mem(IntMem::Ldrh, X6, X5, DICT_SHAPE);
                    self.asm.put(a::logical_imm(Logic::And, W, X6, X6, u64::from(STRING_SHAPE_MASK)));
                    if shape < 4096 {
                        self.asm.put(a::cmp_imm(W, X6, u32::from(shape), false));
                    } else {
                        self.asm.imm(X16, u64::from(shape));
                        self.asm.put(a::cmp(W, X6, X16, Shift::Lsl, 0));
                    }
                    self.asm.b_cond(Cond::Ne, miss);
                    let (base, offset) = if u32::from(shape) & EXTERNAL_VALUES != 0 {
                        self.asm.ldr(X7, X5, DICT_VALUES);
                        (X7, 0)
                    } else { (X5, DICT_VALUES) };
                    let at = offset + i64::from(index) * 8;
                    if op == Op::JS_SET_PROP {
                        self.asm.guard_element_store(X5, X3, miss);
                        self.asm.tag(X6, X3);
                        self.asm.cmp_tag(X6, HEAP_HI);
                        self.asm.b_cond(Cond::Eq, miss);
                        self.asm.str(X3, base, at);
                    } else {
                        self.asm.ldr(X0, base, at);
                        if op == Op::JS_LOAD_METHOD { self.asm.js_method_window(miss); }
                    }
                }
                InlineJs::Table => {
                    self.asm.tag(X6, X2);
                    self.asm.cmp_tag(X6, DICT_HI);
                    self.asm.b_cond(Cond::Ne, miss);
                    self.asm.put(a::logical_imm(Logic::And, X, X5, X2, Value::PAYLOAD_MASK));
                    if op == Op::JS_LOAD_METHOD {
                        // The site's guard is a dict's only while it has no holder slot.
                        self.asm.ldr(X8, X1, JS_SLOT_IC);
                        self.asm.ldr(X6, X8, ATTR_TYPE_ADDR);
                        self.asm.cbz(true, X, X6, miss);
                        let window = self.asm.label();
                        self.asm.js_shared_load(miss, Some(window));
                        self.asm.bind(window);
                        self.asm.js_method_window(miss);
                    } else {
                        self.asm.js_shared_load(miss, Some(hit));
                    }
                }
                InlineJs::Prototype(method) => {
                    self.asm.tag(X6, X2);
                    self.asm.cmp_tag(X6, if method.array { LIST_HI } else { STR_HI });
                    self.asm.b_cond(Cond::Ne, miss);
                    if method.array {
                        // An array's own properties or `[[Prototype]]` override precede the
                        // prototype.
                        self.asm.put(a::logical_imm(Logic::And, X, X5, X2, Value::PAYLOAD_MASK));
                        self.asm.mem(IntMem::LdrW, X6, X5, HDR_AUX);
                        self.asm.put(a::tst_imm(W, X6, u64::from(objects::list::JS_PROPERTIES)));
                        self.asm.b_cond(Cond::Ne, miss);
                    }
                    // The prototype's keys version pins the method's slot.
                    self.asm.imm(X5, method.holder as u64);
                    self.asm.mem(IntMem::LdrW, X6, X5, DICT_KEYS_VERSION);
                    self.asm.imm(X16, u64::from(method.keys));
                    self.asm.put(a::cmp(W, X6, X16, Shift::Lsl, 0));
                    self.asm.b_cond(Cond::Ne, miss);
                    self.asm.imm(X5, method.slot as u64);
                    self.asm.ldr(X0, X5, 0);
                    // A native method of the compiled type and definition, whose definition
                    // decides the receiver.
                    self.asm.tag(X6, X0);
                    self.asm.cmp_tag(X6, HEAP_HI);
                    self.asm.b_cond(Cond::Ne, miss);
                    self.asm.put(a::logical_imm(Logic::And, X, X5, X0, Value::PAYLOAD_MASK));
                    self.asm.ldr(X6, X5, HDR_TY);
                    self.asm.imm(X16, method.method_type as u64);
                    self.asm.put(a::cmp(X, X6, X16, Shift::Lsl, 0));
                    self.asm.b_cond(Cond::Ne, miss);
                    self.asm.ldr(X6, X5, NATIVE_DEF);
                    self.asm.imm(X16, method.def as u64);
                    self.asm.put(a::cmp(X, X6, X16, Shift::Lsl, 0));
                    self.asm.b_cond(Cond::Ne, miss);
                    if method.binds {
                        self.asm.str(X2, X3, 0);
                    } else {
                        self.asm.imm(X7, NO_SELF);
                        self.asm.str(X7, X3, 0);
                    }
                }
            }
            self.asm.bind(hit);
            if let Some(dest) = plan.dest { self.asm.str(X0, BASE, dest as i64 * 8); }
            // The hit falls through to the next instruction, compiled right after.
            section = Some(core::mem::replace(&mut self.asm.section, Section::Cold));
            self.asm.bind(miss);
            if !site_first { self.asm.imm(X1, plan.site as u64); }
        }
        // A property read's leaf may prepare a getter's call in the window above this frame.
        let above = (op == Op::JS_GET_PROP).then(|| self.input.code.framesize() + abi::FRAME_HEADER_SLOTS);
        let getter = above
            .and_then(|window| Some((u8::try_from(ins.a()).ok()?, u8::try_from(window).ok()?)))
            .filter(|&(_, window)| (usize::from(window) + 1) * 8 <= MAX_SLOT_BYTES);
        if let Some(slot) = js::Slot::of(op) {
            if above.is_some() {
                match getter {
                    Some((_, window)) => self.asm.add_const(X3, BASE, i64::from(window) * 8),
                    None => self.asm.imm(X3, 0),
                }
                self.asm.mov(X4, BASE);
            }
            self.asm.branch(a::bl(0), Target::Far(Far::JsSlot(slot)));
        } else {
            self.asm.mov(X0, TH);
            self.call_leaf(plan.helper);
        }
        self.asm.imm(X16, super::MISS);
        self.asm.put(a::cmp(X, X0, X16, Shift::Lsl, 0));
        if let Some((dest, window)) = getter {
            // A miss with the leaf's second result 1 (`js::Read`): the getter in the
            // window runs as a method call through the shared frame stub, its result going
            // to the read's destination; a frame the stub declines takes `slow`.
            let value = self.asm.label();
            self.asm.b_cond(Cond::Ne, value);
            // Exactly the leaf's flag: a miss the stub passed on has the site's address here.
            self.asm.put(a::cmp_imm(X, X1, 1, false));
            self.asm.b_cond(Cond::Ne, slow);
            self.asm.add_const(X2, KBASE, self.delta(pc + len));
            self.asm.imm(X3, u64::from(Ins::abc(Op::CALL_METHOD, dest, window, 0).bits()));
            self.asm.branch_linked(Far::JsCall(true));
            self.asm.b(Target::Label(slow));
            self.asm.bind(value);
        } else {
            self.asm.b_cond(Cond::Eq, slow);
        }
        if let Some(dest) = plan.dest {
            self.asm.str(X0, BASE, dest as i64 * 8);
        }
        if let Some(section) = section {
            self.asm.b(Target::Label(self.pcs[pc + len]));
            self.asm.section = section;
        }
        true
    }

    /// Builds a literal inline when possible, then tries a grant and finally publishes to allocate.
    fn build_literal(&mut self, pc: usize, len: usize, ins: Ins, op: Op) -> bool {
        let (dest, first, count) = (ins.a(), ins.b(), ins.c());
        if dest * 8 > MAX_SLOT_BYTES || (first + count) * 8 > MAX_SLOT_BYTES {
            return false;
        }
        let (template, leaf, helper) = match op {
            Op::BUILD_DICT_SHAPE => {
                let index = self.input.canon[pc + 1].bits() as usize;
                if index * 8 > MAX_SLOT_BYTES {
                    return false;
                }
                (Some(Operand::K(index)), super::try_build_shape as *const (), super::build_shape as *const ())
            }
            Op::BUILD_LIST => (None, super::try_build_list as *const (), build_list as *const ()),
            Op::BUILD_TUPLE => (None, super::try_build_tuple as *const (), build_tuple as *const ()),
            _ => unreachable!(),
        };
        let inline = literal_alloc(self.input, op, template.and_then(|k| self.constant(k)), count);
        let section = self.asm.section;
        let done = self.pcs[pc + len];
        if let Some(plan) = inline {
            let slow = self.asm.label();
            self.inline_literal(plan, (dest, first, count), slow);
            self.asm.b(Target::Label(done));
            self.asm.section = Section::Cold;
            self.asm.bind(slow);
        }
        let use_leaf = inline.is_some() || template.is_some();
        if use_leaf {
            let (items, n) = if let Some(template) = template {
                self.load(X1, template);
                (X2, X3)
            } else {
                (X1, X2)
            };
            self.asm.mov(X0, TH);
            self.asm.add_const(items, BASE, first as i64 * 8);
            self.asm.imm(n, count as u64);
            self.call_leaf(leaf);
            let alloc = self.asm.label();
            self.asm.imm(X16, super::MISS);
            self.asm.put(a::cmp(X, X0, X16, Shift::Lsl, 0));
            self.asm.b_cond(Cond::Eq, alloc);
            self.asm.str(X0, BASE, dest as i64 * 8);
            if inline.is_some() {
                self.asm.b(Target::Label(done));
            }
            self.asm.section = Section::Cold;
            self.asm.bind(alloc);
        }
        if let Some(template) = template {
            self.load(X0, template);
        }
        let args = [Arg::Reg(X0), Arg::Slot(first), Arg::Imm(count as u64)];
        self.call_published(pc, len, helper.addr(), &args[usize::from(template.is_none())..], Some(dest), true);
        if use_leaf {
            self.asm.b(Target::Label(done));
            self.asm.section = section;
        }
        true
    }

    /// `R[dest]` = a new literal of `plan` holding the `count` values at `R[first]`, taken
    /// from its size-class cursor; a value that may be a lazy import (any `OBJ`) or an empty
    /// contiguous grant goes to `leaf` before anything is written.
    fn inline_literal(&mut self, plan: LiteralAlloc, (dest, first, count): (usize, usize, usize), leaf: Label) {
        for index in 0..count {
            self.asm.ldr(X5, BASE, (first + index) as i64 * 8);
            self.asm.tag(X5, X5);
            self.asm.cmp_tag(X5, HEAP_HI);
            self.asm.b_cond(Cond::Eq, leaf);
        }
        self.asm.imm(X9, plan.cursor);
        self.asm.put(a::ldst_pair(
            PairOp::LdpX,
            X0,
            X10,
            PairAddr::Offset(X9, gc::Cursor::TOP_OFFSET as i64),
        ));
        const _: () = assert!(gc::Cursor::LIMIT_OFFSET == gc::Cursor::TOP_OFFSET + 8);
        self.asm.put(a::cmp(X, X0, X10, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Hs, leaf);
        self.asm.add_const(X10, X0, plan.bytes as i64);
        self.asm.str(X10, X9, gc::Cursor::TOP_OFFSET as i64);
        let mut words = plan.words();
        let mut offset = 0;
        while let Some(word) = words.next() {
            let first = self.literal_word(X10, word);
            if let Some(word) = words.next() {
                let second = self.literal_word(X11, word);
                self.asm.put(a::ldst_pair(PairOp::StpX, first, second, PairAddr::Offset(X0, offset)));
            } else {
                self.asm.str(first, X0, offset);
            }
            offset += 16;
        }
        for index in 0..count {
            self.asm.ldr(X10, BASE, (first + index) as i64 * 8);
            self.asm.str(X10, X0, (plan.payload.items_offset() + 8 * index) as i64);
        }
        self.asm.imm(X16, plan.tag);
        self.asm.put(a::logical_reg(Logic::Orr, X, X0, X0, X16, Shift::Lsl, 0));
        self.asm.str(X0, BASE, dest as i64 * 8);
    }

    fn literal_word(&mut self, reg: Gpr, (word, relative): (u64, bool)) -> Gpr {
        if relative {
            self.asm.add_const(reg, X0, word as i64);
        } else if word == 0 {
            return Gpr::ZR;
        } else {
            self.asm.imm(reg, word);
        }
        reg
    }

    fn call_leaf(&mut self, helper: *const ()) {
        self.asm.imm(X16, helper.addr() as u64);
        self.asm.put(a::branch_reg(BranchReg::Blr, X16));
    }

    /// `BR_CMP` with `in`/`not in` (`op`): an exact dict, set or frozenset container and a key
    /// they settle without Python decide through [`membership`] (no allocation, no Python, so
    /// nothing is published); anything else takes the generic step.
    fn compare_membership(&mut self, op: CmpOp, sense: bool, taken: Label, slow: Label) {
        self.asm.mov(X2, X1);
        self.asm.mov(X1, X0);
        self.asm.mov(X0, TH);
        let probe: unsafe extern "C" fn(*mut Thread, Value, Value) -> u64 = membership;
        self.asm.imm(X16, (probe as usize) as u64);
        self.asm.put(a::branch_reg(BranchReg::Blr, X16));
        self.asm.put(a::cmp_imm(X, X0, 2, false));
        self.asm.b_cond(Cond::Eq, slow);
        // Taken when the outcome (found, negated by `not in`) matches the branch sense.
        let on_found = (op == CmpOp::In) == sense;
        self.asm.cbz(on_found, X, X0, taken);
    }

    /// `x0 == x1` for two exact strings (tags in `x2`/`x3`), as the interpreter's
    /// `quick_string_equality`: the same object, different lengths, two single code units of
    /// width one, or two computed hashes that differ decide; other string pairs take `slow`.
    /// Falls through, with `x0`..`x3` kept, unless both are exact strings.
    fn string_equality(&mut self, equal: Label, unequal: Label, slow: Label) {
        let strings = self.asm.label();
        self.asm.cmp_tag(X2, STR_HI);
        self.asm.and_cmp_tag(X3, STR_HI);
        self.asm.b_cond(Cond::Eq, strings);
        let section = core::mem::replace(&mut self.asm.section, Section::Cold);
        self.asm.bind(strings);
        self.asm.put(a::cmp(X, X0, X1, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Eq, equal);
        self.asm
            .put(a::logical_imm(Logic::And, X, X4, X0, Value::PAYLOAD_MASK));
        self.asm
            .put(a::logical_imm(Logic::And, X, X5, X1, Value::PAYLOAD_MASK));
        self.asm.ldr(X6, X4, STR_LENGTH);
        self.asm.ldr(X7, X5, STR_LENGTH);
        self.asm.put(a::cmp(X, X6, X7, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Ne, unequal);
        let hashed = self.asm.label();
        self.asm.put(a::cmp_imm(X, X6, 1, false));
        self.asm.b_cond(Cond::Ne, hashed);
        // One code unit each: inline (no append-buffer prefix) and one byte wide (width bits 0
        // or 1) compare the byte; a wider unit takes the generic step.
        for string in [X4, X5] {
            self.asm.mem(IntMem::LdrW, X8, string, STR_STATE);
            self.asm.put(a::tst_imm(W, X8, u64::from(Str::PREFIX_FLAG)));
            self.asm.b_cond(Cond::Ne, slow);
            self.asm.put(a::logical_imm(Logic::And, W, X8, X8, 7));
            self.asm.put(a::cmp_imm(W, X8, 1, false));
            self.asm.b_cond(Cond::Hi, slow);
        }
        self.asm.mem(IntMem::Ldrb, X8, X4, STR_DATA);
        self.asm.mem(IntMem::Ldrb, X9, X5, STR_DATA);
        self.asm.put(a::cmp(W, X8, X9, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Eq, equal);
        self.asm.b(Target::Label(unequal));
        // Longer strings: two computed hashes that differ make them unequal.
        self.asm.bind(hashed);
        self.asm.ldr(X8, X4, STR_HASH);
        self.asm.ldr(X9, X5, STR_HASH);
        self.asm.put(a::cmn_imm(X, X8, 1, false));
        self.asm.b_cond(Cond::Eq, slow);
        self.asm.put(a::cmn_imm(X, X9, 1, false));
        self.asm.b_cond(Cond::Eq, slow);
        self.asm.put(a::cmp(X, X8, X9, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Ne, unequal);
        self.asm.b(Target::Label(slow));
        self.asm.section = section;
    }

    /// `R[dest] = left <op> right` for two numbers: immediate ints exactly (V4 overflow
    /// checks), any mix with a float in double precision; everything else takes the generic
    /// step. `TrueDiv` divides as doubles (exact for immediate ints) unless the divisor is 0.
    fn arith(
        &mut self,
        pc: usize,
        len: usize,
        dest: usize,
        (left, right): (Operand, Operand),
        op: Arith,
    ) -> bool {
        if dest * 8 > MAX_SLOT_BYTES {
            return false;
        }
        // A constant operand that is no number (`"%s" % x`, `a + ":"`): the template could
        // never hit, so the instruction is a generic step.
        let number = |constant: Option<Value>| {
            constant.is_none_or(|value| {
                let tag = value.to_bits() >> 47;
                tag <= INT_HI
            })
        };
        if !number(self.constant(left)) || !number(self.constant(right)) {
            return false;
        }
        let slow = self.slow(pc, len);
        if let Some((delta, constant)) = small_delta(op, self.constant(right)) {
            if !self.load(X0, left) { return false; }
            let (float, store) = (self.asm.label(), self.asm.label());
            self.asm.tag(X2, X0);
            self.asm.cmp_tag(X2, INT_HI);
            self.asm.b_cond(Cond::Ne, float);
            if delta != 0 {
                self.asm.put(a::shift_imm(Shift::Lsl, X, X0, X0, 17));
                let alu = if delta < 0 { AddSub::Subs } else { AddSub::Adds };
                self.asm.put(a::add_imm(alu, X, X0, X0, delta.unsigned_abs() << 5, true));
                self.asm.b_cond(Cond::Vs, slow);
                self.asm.box_shifted(X0, X2);
            }
            let section = core::mem::replace(&mut self.asm.section, Section::Cold);
            self.asm.bind(float);
            self.asm.b_cond(Cond::Hi, slow);
            self.asm.put(a::fmov_from_gpr(D0, X0));
            self.asm.imm(X17, constant.to_bits());
            self.asm.put(a::fmov_from_gpr(D1, X17));
            let fop = if op == Arith::Add { a::Fp2::Fadd } else { a::Fp2::Fsub };
            self.asm.put(Ok(a::fp2(fop, D0, D0, D1)));
            self.asm.put(a::fmov_to_gpr(X0, D0));
            self.asm.b(Target::Label(store));
            self.asm.section = section;
            self.asm.bind(store);
            self.asm.str(X0, BASE, dest as i64 * 8);
            return true;
        }
        if !self.load(X0, left) || !self.load(X1, right) {
            return false;
        }
        let mixed = self.asm.label();
        let store = self.asm.label();
        self.number_tags();
        if op != Arith::TrueDiv {
            let int_only = op.int_only();
            self.int_pair(if int_only { slow } else { mixed });
            if matches!(op, Arith::And | Arith::Or | Arith::Xor) {
                // AND and OR preserve the common tag; only XOR must restore it.
                let logic = match op {
                    Arith::And => Logic::And,
                    Arith::Or => Logic::Orr,
                    _ => Logic::Eor,
                };
                self.asm
                    .put(a::logical_reg(logic, X, X6, X0, X1, Shift::Lsl, 0));
                if op == Arith::Xor {
                    self.asm.box_int(X6, X2);
                }
            } else if int_only || matches!(op, Arith::Mod | Arith::FloorDiv) {
                self.asm.sext(X4, X0);
                self.asm.sext(X5, X1);
                if matches!(op, Arith::Mod | Arith::FloorDiv) {
                    // Correct a nonzero truncated remainder whose sign differs from the divisor.
                    self.asm.cbz(false, X, X5, slow);
                    self.asm.put(a::data_reg(a::DataReg::Sdiv, X, X6, X4, X5));
                    self.asm.put(a::mul3(a::MulOp::Msub, X, X7, X6, X5, X4));
                    let exact = self.asm.label();
                    self.asm.cbz(false, X, X7, exact);
                    self.asm
                        .put(a::logical_reg(Logic::Eor, X, X8, X7, X5, Shift::Lsl, 0));
                    self.asm.tbz(false, X8, 63, exact);
                    self.asm.put(a::add_imm(AddSub::Sub, X, X6, X6, 1, false));
                    self.asm
                        .put(a::add_shifted(AddSub::Add, X, X7, X7, X5, Shift::Lsl, 0));
                    self.asm.bind(exact);
                    if op == Arith::Mod {
                        self.asm.mov(X6, X7);
                    }
                } else {
                    // Unsigned comparison also rejects negative counts.
                    let limit = if op == Arith::Rshift { 63 } else { 46 };
                    self.asm.put(a::cmp_imm(X, X5, limit, false));
                    self.asm.b_cond(Cond::Hi, slow);
                    if op == Arith::Rshift {
                        self.asm.put(a::data_reg(a::DataReg::Asr, X, X6, X4, X5));
                    } else {
                        self.asm.put(a::data_reg(a::DataReg::Lsl, X, X6, X4, X5));
                        self.asm.put(a::data_reg(a::DataReg::Asr, X, X7, X6, X5));
                        self.asm.put(a::cmp(X, X7, X4, Shift::Lsl, 0));
                        self.asm.b_cond(Cond::Ne, slow);
                    }
                }
                if matches!(op, Arith::FloorDiv | Arith::Lshift) {
                    // The quotient or shift result may fit 64 bits but not the signed payload.
                    self.asm.sext(X8, X6);
                    self.asm.put(a::cmp(X, X8, X6, Shift::Lsl, 0));
                    self.asm.b_cond(Cond::Ne, slow);
                }
                self.asm.box_int(X6, X2);
                if !int_only {
                    self.asm.b(Target::Label(store));
                }
            } else {
                // A signed payload fits 47 bits iff its shifted result fits 64.
                self.asm.put(a::shift_imm(Shift::Lsl, X, X4, X0, 17));
                if op == Arith::Mul {
                    self.asm.sext(X5, X1);
                    self.asm.put(a::mul(X, X6, X4, X5));
                    self.asm.put(a::mulh(true, X7, X4, X5));
                    self.asm.put(a::cmp(X, X7, X6, Shift::Asr, 63));
                    self.asm.b_cond(Cond::Ne, slow);
                } else {
                    let alu = if op == Arith::Add {
                        AddSub::Adds
                    } else {
                        AddSub::Subs
                    };
                    self.asm
                        .put(a::add_shifted(alu, X, X6, X4, X1, Shift::Lsl, 17));
                    self.asm.b_cond(Cond::Vs, slow);
                }
                self.asm.box_shifted(X6, X2);
                self.asm.b(Target::Label(store));
            }
        }
        self.asm.bind(mixed);
        if op.int_only() {
            self.asm.bind(store);
            self.asm.str(X6, BASE, dest as i64 * 8);
            return true;
        }
        self.asm.load_double(X0, X2, D0, slow);
        self.asm.load_double(X1, X3, D1, slow);
        if matches!(op, Arith::Mod | Arith::FloorDiv) {
            self.call_leaf(if op == Arith::Mod {
                super::float_divmod::<true> as *const ()
            } else {
                super::float_divmod::<false> as *const ()
            });
            self.asm.imm(X16, super::MISS);
            self.asm.put(a::cmp(X, X0, X16, Shift::Lsl, 0));
            self.asm.b_cond(Cond::Eq, slow);
            self.asm.mov(X6, X0);
        } else {
            let fop = match op {
                Arith::Add => a::Fp2::Fadd,
                Arith::Sub => a::Fp2::Fsub,
                Arith::Mul => a::Fp2::Fmul,
                Arith::TrueDiv => {
                    self.asm.put(Ok(a::fcmp(false, D1, None)));
                    self.asm.b_cond(Cond::Eq, slow);
                    a::Fp2::Fdiv
                }
                Arith::And
                | Arith::Or
                | Arith::Xor
                | Arith::Mod
                | Arith::FloorDiv
                | Arith::Lshift
                | Arith::Rshift => return false,
            };
            self.asm.put(Ok(a::fp2(fop, D2, D0, D1)));
            self.asm.put(a::fmov_to_gpr(X6, D2));
        }
        self.asm.bind(store);
        self.asm.str(X6, BASE, dest as i64 * 8);
        true
    }

    /// Inline transfer to the return address in `x0` of the caller frame now at `BASE`.
    /// Without the trace engine no anchor byte can stand there, so the map lookup runs
    /// inline (mirroring `x64::Compiler::return_transfer`); everything else takes the
    /// runtime transfer.
    fn return_transfer(&mut self) {
        if self.input.loop_traces {
            self.asm.b(Target::Label(self.to_transfer));
            return;
        }
        self.asm.ldr(X16, BASE, FUNC);
        self.asm
            .put(a::logical_imm(Logic::And, X, X16, X16, Value::PAYLOAD_MASK));
        self.asm.ldr(KBASE, X16, FUNC_KBASE);
        self.asm.mem(IntMem::Ldrb, X16, TH, ALLOWED);
        self.asm.cbz(false, W, X16, self.to_continue);
        self.asm.ldr(X16, KBASE, K_BASELINE);
        self.asm.cbz(false, X, X16, self.to_transfer);
        self.asm.put(a::ldst_pair(
            PairOp::LdpX,
            X17,
            X9,
            PairAddr::Offset(X16, record_offsets::WORDS as i64),
        ));
        self.asm
            .put(a::add_shifted(AddSub::Sub, X, X17, X0, X17, Shift::Lsl, 0));
        self.asm.put(a::cmp(X, X17, X9, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Hs, self.to_continue);
        self.asm.ldr(X9, X16, record_offsets::MAP as i64);
        self.asm.put(a::ldst(
            IntMem::LdrW,
            X9,
            Addr::Index(X9, X17, IndexExt::Lsl, false),
        ));
        self.asm.cbz(false, W, X9, self.to_continue);
        self.asm.ldr(X16, X16, record_offsets::START as i64);
        self.asm
            .put(a::add_shifted(AddSub::Add, X, X16, X16, X9, Shift::Lsl, 0));
        self.asm.put(a::branch_reg(BranchReg::Br, X16));
    }

    /// Return to guest code (`PY`), the C caller (`ENTRY`), or a supported continuation,
    /// without materializing a frame. The hot `PY` return and transfer run inline; other
    /// frame kinds use the shared runtime stub.
    fn ret(&mut self, pc: usize, len: usize, source: Option<usize>, incoming: Cached) -> bool {
        let slow = self.slow(pc, len);
        let fast_body = self.asm.label();
        let cached = match source {
            Some(slot) if matches!(incoming, Cached::Value(s) | Cached::Int(s) if s == slot) => {
                if slot * 8 > MAX_SLOT_BYTES {
                    return false;
                }
                true
            }
            _ => false,
        };
        if cached {
            self.asm.bind(fast_body);
        } else {
            self.bind_here(pc);
            match source {
                Some(source) => {
                    if !self.load(X0, Operand::R(source)) {
                        return false;
                    }
                }
                None => self.asm.imm(X0, NONE),
            }
        }
        let non_py = self.asm.label();
        self.asm.put(a::ldst_pair(
            PairOp::LdpX,
            X11,
            X9,
            PairAddr::Offset(BASE, CALLER_BASE),
        ));
        self.asm.put(a::tst_imm(X, X9, 3));
        self.asm.b_cond(Cond::Ne, non_py);
        self.asm.ldr(X10, BASE, INFO);
        self.asm.tbz(true, X10, INFO_FRAME_OBJECT_BIT, slow);
        self.asm.put(a::logical_imm(Logic::And, X, X12, X10, 0xffff));
        self.asm.put(a::ldst(
            IntMem::StrX,
            X0,
            Addr::Index(X11, X12, IndexExt::Lsl, true),
        ));
        self.asm.mem(IntMem::LdrW, X13, TH, TH_DEPTH);
        self.asm.put(a::add_imm(AddSub::Sub, W, X13, X13, 1, false));
        self.asm.mem(IntMem::StrW, X13, TH, TH_DEPTH);
        self.asm.mov(BASE, X11);
        self.asm.mov(X0, X9);
        self.return_transfer();
        let section = core::mem::replace(&mut self.asm.section, Section::Cold);
        if cached {
            self.asm.bind(self.pcs[pc]);
            let slot = source.expect("cached return has a source slot");
            self.asm.ldr(X0, BASE, slot as i64 * 8);
            self.asm.b(Target::Label(fast_body));
        }
        self.asm.bind(non_py);
        // The shared dispatcher handles ENTRY and supported continuations; unsupported
        // frames return here with the guest frame intact for the generic step.
        self.asm.branch_linked(Far::Return(source.is_some()));
        self.asm.b(Target::Label(slow));
        self.asm.section = section;
        true
    }

    /// `ENTER`: the entry counter, the stack check, the high-water mark, and `UNBOUND` in the
    /// non-parameter locals (design §6).
    fn enter(&mut self, pc: usize, len: usize) -> bool {
        let code = self.input.code;
        let (framesize, first, locals) = (code.framesize(), code.clear_start(), code.nlocals());
        if locals * 8 > MAX_SLOT_BYTES || (framesize + abi::FRAME_HEADER_SLOTS) * 8 >= 1 << 24 {
            return false;
        }
        if self.input.entry_traces {
            let (body, hook) = (self.asm.label(), self.asm.label());
            self.asm.imm(X16, code.jit_entry_address().addr() as u64);
            self.asm.ldr(X5, X16, 0);
            self.asm.cbz(false, X, X5, body);
            self.asm.mem(IntMem::Ldrb, X12, X5, core::mem::offset_of!(vm::jit_api::EntrySlot, trace) as i64);
            self.asm.cbz(true, W, X12, hook);
            self.asm.bind(body);
            let section = core::mem::replace(&mut self.asm.section, Section::Cold);
            self.asm.bind(hook);
            self.asm.mov(X0, SHARED);
            self.asm.mov(X1, TH);
            self.asm.add_const(X2, KBASE, self.delta(pc));
            self.asm.mov(X3, BASE);
            self.asm.mov(X4, KBASE);
            self.asm.branch(a::bl(0), Target::Far(Far::EnterTrace));
            self.asm.cbz(true, X, X0, self.to_leave);
            self.asm.b(Target::Label(body));
            self.asm.section = section;
        }
        let slow = self.slow(pc, len);
        if self.input.counters {
            self.asm.mem(IntMem::Ldrh, X9, KBASE, K_ENTRY_COUNTER);
            self.asm.put(a::add_imm(AddSub::Subs, W, X9, X9, 1, false));
            self.asm.b_cond(Cond::Eq, slow);
        }
        self.asm.add_const(
            X10,
            BASE,
            ((framesize + abi::FRAME_HEADER_SLOTS) * 8) as i64,
        );
        self.asm.put(a::ldst_pair(
            PairOp::LdpX,
            X11,
            X12,
            PairAddr::Offset(TH, TH_STACK_END),
        ));
        self.asm.put(a::cmp(X, X10, X11, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Hi, slow);
        let header = (abi::FRAME_HEADER_SLOTS * 8) as u32;
        self.asm
            .put(a::add_imm(AddSub::Sub, X, X10, X10, header, false));
        self.asm.put(a::cmp(X, X10, X12, Shift::Lsl, 0));
        let low = self.asm.label();
        self.asm.b_cond(Cond::Ls, low);
        self.asm.str(X10, TH, TH_HIGH_WATER);
        self.asm.bind(low);
        if first < locals {
            self.asm.imm(X12, UNBOUND);
            let mut slot = first;
            while slot + 1 < locals && (slot as i64) * 8 <= 504 {
                self.asm.put(a::ldst_pair(
                    PairOp::StpX,
                    X12,
                    X12,
                    PairAddr::Offset(BASE, slot as i64 * 8),
                ));
                slot += 2;
            }
            while slot < locals {
                self.asm.str(X12, BASE, slot as i64 * 8);
                slot += 1;
            }
        }
        if self.input.counters {
            self.asm.mem(IntMem::Strh, X9, KBASE, K_ENTRY_COUNTER);
        }
        true
    }
}

impl Compiler<'_, '_> {
    /// Loads the object in `R[source]` into `x0`, branches to `slow` unless it is a heap
    /// value (with `numbers`, also an immediate int or a float), and leaves its address (an
    /// immediate's payload) in `x2` and its type's version in `w4`. A version guard matches
    /// an immediate only for a plan recorded on an `int` or `float` receiver, whose hit
    /// reads nothing of the receiver (`x2` is no address then).
    fn heap_version(&mut self, source: usize, slow: Label, numbers: bool) -> bool {
        if !self.load(X0, Operand::R(source)) {
            return false;
        }
        let (immediate, typed) = (self.asm.label(), self.asm.label());
        self.asm.tag(X1, X0);
        self.asm.cmp_tag(X1, HEAP_HI);
        let below = if numbers { immediate } else { slow };
        self.asm.b_cond(Cond::Lo, below);
        self.asm
            .put(a::logical_imm(Logic::And, X, X2, X0, Value::PAYLOAD_MASK));
        self.asm.ldr(X3, X2, HDR_TY);
        self.asm.bind(typed);
        self.asm.mem(IntMem::LdrW, X4, X3, TYPE_VERSION);
        if numbers {
            let (int, float) = self.input.numbers;
            let section = core::mem::replace(&mut self.asm.section, Section::Cold);
            self.asm.bind(immediate);
            self.asm
                .put(a::logical_imm(Logic::And, X, X2, X0, Value::PAYLOAD_MASK));
            self.asm.imm(X3, int as u64);
            self.asm.cmp_tag(X1, INT_HI);
            self.asm.b_cond(Cond::Eq, typed);
            // Below the tagged space every value is a float.
            self.asm.cmp_tag(X1, TAG_BASE);
            self.asm.b_cond(Cond::Hs, slow);
            self.asm.imm(X3, float as u64);
            self.asm.b(Target::Label(typed));
            self.asm.section = section;
        }
        true
    }

    /// Branches to `to` when `w4` is `version`.
    fn on_version(&mut self, version: u32, to: Label) {
        self.asm.imm(X16, u64::from(version));
        self.asm.put(a::cmp(W, X4, X16, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Eq, to);
    }

    /// Branches to `slow` unless `w4` is `version`.
    fn off_version(&mut self, version: u32, slow: Label) {
        self.asm.imm(X16, u64::from(version));
        self.asm.put(a::cmp(W, X4, X16, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Ne, slow);
    }

    /// `x6` = inline value `index` of the `Instance` at `x2`, or `slow` when it is beyond the
    /// instance's used slots or unset.
    fn inline_value(&mut self, index: u32, slow: Label) -> bool {
        if index > 4095 {
            return false;
        }
        self.inline_index_check(index, slow);
        self.asm.ldr(X6, X2, INLINE_VALUES + i64::from(index) * 8);
        self.asm.imm(X16, UNBOUND);
        self.asm.put(a::cmp(X, X6, X16, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Eq, slow);
        true
    }

    /// Branches to `slow` unless inline slot `index` is below the `Instance`'s used count.
    fn inline_index_check(&mut self, index: u32, slow: Label) {
        self.asm.mem(IntMem::LdrW, X5, X2, HDR_AUX);
        self.asm.slot_count(X5, X5, 8);
        self.asm.put(a::cmp_imm(W, X5, index, false));
        self.asm.b_cond(Cond::Ls, slow);
    }

    /// `x7` = trailing field `field` of the builtin-family object at `x2` (a subclass
    /// instance), located by the first `objects::instance::KNOWN_FIELDS` formula whose family
    /// and pinned word match, or by a published native payload's content size, then `loaded`;
    /// `slow` when none does. Uses `x5` and `x16`.
    fn family_field(&mut self, field: u32, loaded: Label, slow: Label) {
        let tail = i64::from(field) * 8;
        for &(kind, at) in objects::instance::KNOWN_FIELDS {
            let next = self.asm.label();
            self.asm.mem(IntMem::Ldrb, X5, X2, HDR_KIND);
            self.asm.put(a::cmp_imm(W, X5, kind as u32, false));
            self.asm.b_cond(Cond::Ne, next);
            if let Some(pin) = at.pin {
                let (mem, width, all) =
                    if pin.wide { (IntMem::LdrX, X, u64::MAX) } else { (IntMem::LdrW, W, u64::from(u32::MAX)) };
                self.asm.mem(mem, X5, X2, pin.offset as i64);
                if pin.mask != all {
                    self.asm.imm(X16, pin.mask);
                    self.asm.put(a::logical_reg(Logic::And, width, X5, X5, X16, Shift::Lsl, 0));
                }
                self.asm.imm(X16, pin.value);
                self.asm.put(a::cmp(width, X5, X16, Shift::Lsl, 0));
                self.asm.b_cond(Cond::Ne, next);
            }
            if let Some(count) = at.count {
                // `round_up(base + (count << shift), 8) + extra`, from the length word.
                let mem = if count.wide { IntMem::LdrX } else { IntMem::LdrW };
                self.asm.mem(mem, X5, X2, count.offset as i64);
                let aligned = at.base % 8 == 0 && at.shift >= 3;
                self.asm.imm(X16, (at.base + if aligned { 0 } else { 7 }) as u64);
                self.asm.put(a::add_shifted(AddSub::Add, X, X5, X16, X5, Shift::Lsl, at.shift));
                if !aligned {
                    self.asm.put(a::logical_imm(Logic::And, X, X5, X5, !7u64));
                }
                self.asm.put(a::add_shifted(AddSub::Add, X, X5, X2, X5, Shift::Lsl, 0));
                self.asm.ldr(X7, X5, at.extra as i64 + tail);
            } else {
                self.asm.ldr(X7, X2, at.offset(0) as i64 + tail);
            }
            self.asm.b(Target::Label(loaded));
            self.asm.bind(next);
        }
        // A published native payload: its static operations table holds the content size.
        self.asm.mem(IntMem::Ldrb, X5, X2, HDR_KIND);
        self.asm.put(a::cmp_imm(W, X5, ObjKind::Native as u32, false));
        self.asm.b_cond(Cond::Ne, slow);
        self.asm.ldr(X5, X2, objects::native::Native::OPERATIONS_OFFSET as i64);
        self.asm.cbz(false, X, X5, slow);
        self.asm.ldr(X5, X5, objects::native::Native::CONTENT_SIZE_OFFSET as i64);
        self.asm.put(a::add_imm(AddSub::Add, X, X5, X5, 7, false));
        self.asm.put(a::logical_imm(Logic::And, X, X5, X5, !7u64));
        self.asm.put(a::add_shifted(AddSub::Add, X, X5, X2, X5, Shift::Lsl, 0));
        self.asm.ldr(X7, X5, tail);
        self.asm.b(Target::Label(loaded));
    }

    /// The guard chain of `plans` on the object in `R[source]`: each hit leaves its value in
    /// `x6` and continues at `done`; no match takes `slow`.
    fn attr_chain(
        &mut self,
        source: usize,
        plans: &[(u32, Hit)],
        slow: Label,
        done: Label,
    ) -> bool {
        if !self.heap_version(source, slow, true) {
            return false;
        }
        let Some(last) = plans.len().checked_sub(1) else {
            self.asm.b(Target::Label(slow));
            return true;
        };
        let arms: Vec<Label> = plans[..last].iter().map(|_| self.asm.label()).collect();
        for (&(version, _), &arm) in plans.iter().zip(&arms) {
            self.on_version(version, arm);
        }
        // The last plan's hit follows its guard; the other hits jump to `done`, but for the
        // one emitted last (the caller binds `done` after the chain).
        self.off_version(plans[last].0, slow);
        for plan in core::iter::once(last).chain(0..last) {
            if plan != last {
                self.asm.bind(arms[plan]);
            }
            match plans[plan].1 {
                Hit::Inline(index) => {
                    if !self.inline_value(index, slow) {
                        return false;
                    }
                }
                Hit::Constant(bits) => self.asm.imm(X6, bits),
                Hit::OfClass(bits, class_version) => {
                    self.asm.mem(IntMem::LdrW, X5, X2, TYPE_VERSION);
                    self.asm.imm(X16, u64::from(class_version));
                    self.asm.put(a::cmp(W, X5, X16, Shift::Lsl, 0));
                    self.asm.b_cond(Cond::Ne, slow);
                    self.asm.imm(X6, bits);
                }
                Hit::Unshadowed(bits, field) => {
                    if field == u32::from(objects::instance::INLINE_DICT_FIELD) {
                        self.asm.mem(IntMem::Ldrb, X5, X2, HDR_KIND);
                        self.asm
                            .put(a::cmp_imm(W, X5, ObjKind::Instance as u32, false));
                        self.asm.b_cond(Cond::Ne, slow);
                        // While `limit != 0` (bits 16..24 of `hdr.aux`), no dict exists.
                        self.asm.mem(IntMem::LdrW, X5, X2, HDR_AUX);
                        self.asm
                            .put(a::logical_imm(Logic::And, W, X5, X5, 0x00ff_0000));
                        self.asm.cbz(false, W, X5, slow);
                        self.asm.imm(X6, bits);
                    } else {
                        if field > 4000 {
                            return false;
                        }
                        let plain = self.asm.label();
                        let loaded = self.asm.label();
                        self.asm.mem(IntMem::Ldrb, X5, X2, HDR_KIND);
                        self.asm
                            .put(a::cmp_imm(W, X5, ObjKind::Instance as u32, false));
                        self.asm.b_cond(Cond::Ne, plain);
                        // The trailing fields follow the inline slots (`capacity` of them).
                        self.asm.mem(IntMem::LdrW, X16, X2, HDR_AUX);
                        self.asm.put(a::logical_imm(Logic::And, W, X16, X16, 0xff));
                        self.asm
                            .put(a::add_shifted(AddSub::Add, X, X7, X2, X16, Shift::Lsl, 3));
                        self.asm.ldr(X7, X7, INLINE_VALUES + i64::from(field) * 8);
                        self.asm.b(Target::Label(loaded));
                        self.asm.bind(plain);
                        self.family_field(field, loaded, slow);
                        self.asm.bind(loaded);
                        self.asm.imm(X16, UNBOUND);
                        self.asm.put(a::cmp(X, X7, X16, Shift::Lsl, 0));
                        self.asm.b_cond(Cond::Ne, slow);
                        self.asm.imm(X6, bits);
                    }
                }
            }
            if plan != last.saturating_sub(1) {
                self.asm.b(Target::Label(done));
            }
        }
        true
    }

    /// `LOAD_ATTR_DICT`, `LOAD_ATTR_CLASS` (instance receivers), `LOAD_ATTR_POLY`.
    fn load_attr(&mut self, pc: usize, len: usize, ins: Ins, op: Op) -> bool {
        let Some(plans) = plans(self.input, op, ins.c()) else {
            return false;
        };
        if ins.a() * 8 > MAX_SLOT_BYTES {
            return false;
        }
        let slow = self.ic_slow(pc, len);
        let done = self.asm.label();
        if !self.attr_chain(ins.b(), &plans, slow, done) {
            return false;
        }
        self.asm.bind(done);
        self.asm.str(X6, BASE, ins.a() as i64 * 8);
        true
    }

    /// `LOAD_METHOD_FUNC`, `LOAD_METHOD_POLY`: the function to `R[A]`, the receiver to
    /// `R[A+2]` (F6).
    fn load_method(&mut self, pc: usize, len: usize, ins: Ins, op: Op) -> bool {
        let Some(plans) = plans(self.input, op, ins.c()) else {
            return false;
        };
        if (ins.a() + 2) * 8 > MAX_SLOT_BYTES {
            return false;
        }
        let slow = self.ic_slow(pc, len);
        let done = self.asm.label();
        if !self.attr_chain(ins.b(), &plans, slow, done) {
            return false;
        }
        self.asm.bind(done);
        self.asm.str(X6, BASE, ins.a() as i64 * 8);
        self.asm.str(X0, BASE, (ins.a() as i64 + 2) * 8);
        true
    }

    /// `STORE_ATTR_DICT` into an unwatched `Instance` (the barrier would do nothing):
    /// overwriting a set inline value, or appending the next one; gaps and watched owners
    /// take the generic step.
    fn store_attr(&mut self, pc: usize, len: usize, ins: Ins) -> bool {
        let Some(record) = self.input.code.attr_sites().get(ins.c()) else {
            return false;
        };
        self.store_inline_attr(pc, len, ins, record.type_version, record.index)
    }

    fn store_inline_attr(&mut self, pc: usize, len: usize, ins: Ins, version: u32, index: u32) -> bool {
        if !versioned(version) || index > 4095 || ins.a() * 8 > MAX_SLOT_BYTES {
            return false;
        }
        let slow = self.ic_slow(pc, len);
        if !self.heap_version(ins.b(), slow, false) {
            return false;
        }
        self.off_version(version, slow);
        self.asm.ldr(X7, BASE, ins.a() as i64 * 8);
        self.asm.guard_element_store(X2, X7, slow);
        // `used > index`: overwrite a set slot; `used == index < limit`: append the next
        // slot (`Instance::store_appended` without a gap: the value, then `used` + 1).
        let (overwrite, done) = (self.asm.label(), self.asm.label());
        self.asm.mem(IntMem::LdrW, X5, X2, HDR_AUX);
        self.asm.slot_count(X6, X5, 8);
        self.asm.put(a::cmp_imm(W, X6, index, false));
        self.asm.b_cond(Cond::Hi, overwrite);
        self.asm.b_cond(Cond::Ne, slow);
        self.asm.slot_count(X6, X5, 16);
        self.asm.put(a::cmp_imm(W, X6, index, false));
        self.asm.b_cond(Cond::Ls, slow);
        self.asm.str(X7, X2, INLINE_VALUES + i64::from(index) * 8);
        self.asm
            .put(a::add_imm(AddSub::Add, W, X5, X5, 1 << 8, false));
        self.asm.mem(IntMem::StrW, X5, X2, HDR_AUX);
        self.asm.b(Target::Label(done));
        self.asm.bind(overwrite);
        self.asm.ldr(X6, X2, INLINE_VALUES + i64::from(index) * 8);
        self.asm.imm(X16, UNBOUND);
        self.asm.put(a::cmp(X, X6, X16, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Eq, slow);
        self.asm.str(X7, X2, INLINE_VALUES + i64::from(index) * 8);
        self.asm.bind(done);
        true
    }

    /// Access a materialized closure cell. REF copies the cell itself; LOAD checks for
    /// an empty cell; STORE needs no slow barrier when the owner or value proves it.
    fn cell_op(&mut self, pc: usize, len: usize, ins: Ins, op: Op) -> bool {
        let (descriptor, slot) = if op == Op::STORE_CELL { (ins.a(), ins.d()) } else { (ins.d(), ins.a()) };
        let Some(desc) = self.input.code.cells().get(descriptor).copied() else { return false };
        if slot * 8 > MAX_SLOT_BYTES { return false; }
        match desc.source {
            CellSource::Slot(slot) => {
                if !self.load(X0, Operand::R(slot as usize)) {
                    return false;
                }
            }
            CellSource::LazySlot(_) => return false,
            CellSource::Value(_) if op == Op::STORE_CELL => return false,
            CellSource::Closure(entry) | CellSource::Value(entry) => {
                self.asm.ldr(X0, BASE, FUNC);
                self.asm
                    .put(a::logical_imm(Logic::And, X, X0, X0, Value::PAYLOAD_MASK));
                self.asm.ldr(X0, X0, FUNC_CLOSURE);
                self.asm
                    .put(a::logical_imm(Logic::And, X, X0, X0, Value::PAYLOAD_MASK));
                self.asm.ldr(X0, X0, TUPLE_ITEMS + i64::from(entry) * 8);
            }
        }
        // A captured value is what both `LOAD_CELL` and `CELL_REF` give.
        if op == Op::CELL_REF || matches!(desc.source, CellSource::Value(_)) {
            self.asm.str(X0, BASE, slot as i64 * 8);
            return true;
        }
        self.asm.put(a::logical_imm(Logic::And, X, X0, X0, Value::PAYLOAD_MASK));
        let slow = self.slow(pc, len);
        if op == Op::STORE_CELL {
            self.asm.ldr(X1, BASE, slot as i64 * 8);
            self.asm.guard_element_store(X0, X1, slow);
            self.asm.str(X1, X0, CELL_CONTENTS);
        } else {
            self.asm.ldr(X1, X0, CELL_CONTENTS);
            self.asm.imm(X16, UNBOUND);
            self.asm.put(a::cmp(X, X1, X16, Shift::Lsl, 0));
            self.asm.b_cond(Cond::Eq, slow);
            self.asm.str(X1, BASE, slot as i64 * 8);
        }
        true
    }

    /// Allocate only from the current GC grant, or retry the original MAKE_CELL with the
    /// original slot intact. A new lazy binding remains unboxed until it escapes.
    fn make_cell(&mut self, pc: usize, len: usize, ins: Ins) -> bool {
        use compiler::opflags::{MAKE_CELL_LAZY_EMPTY, MAKE_CELL_LAZY_NEXT};
        let slot = ins.a();
        if slot * 8 > MAX_SLOT_BYTES { return false; }
        match ins.d() as u32 {
            MAKE_CELL_LAZY_EMPTY => return self.store_bits(slot, UNBOUND),
            MAKE_CELL_LAZY_NEXT => return false,
            _ => {}
        };
        if ins.d() == 0 { self.asm.imm(X1, UNBOUND); } else { self.asm.ldr(X1, BASE, slot as i64 * 8); }
        self.asm.mov(X0, TH);
        self.call_leaf(super::try_cell as *const ());
        let slow = self.slow(pc, len);
        self.asm.imm(X16, super::MISS);
        self.asm.put(a::cmp(X, X0, X16, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Eq, slow);
        self.asm.str(X0, BASE, slot as i64 * 8);
        true
    }

    /// `LOAD_GLOBAL_CACHED`: the globals' (and builtins') keys versions, then the entry.
    fn load_global(&mut self, pc: usize, len: usize, ins: Ins) -> bool {
        let Some(record) = self.input.code.global_sites().get(ins.d()) else {
            return false;
        };
        let (globals, builtins, slot) =
            (record.globals_version, record.builtins_version, record.slot);
        if !versioned(globals) || (builtins != 0 && !versioned(builtins)) || slot.is_null() {
            return false;
        }
        if ins.a() * 8 > MAX_SLOT_BYTES {
            return false;
        }
        let slow = self.ic_slow(pc, len);
        self.asm.ldr(X1, BASE, FUNC);
        self.asm
            .put(a::logical_imm(Logic::And, X, X1, X1, Value::PAYLOAD_MASK));
        self.dict_version(X1, FUNC_GLOBALS, globals, slow);
        if builtins != 0 {
            self.dict_version(X1, FUNC_BUILTINS, builtins, slow);
        }
        self.asm.imm(X3, slot.addr() as u64);
        self.asm.ldr(X0, X3, 0);
        self.asm.str(X0, BASE, ins.a() as i64 * 8);
        true
    }

    /// `NEG`: `R[A] = -R[D]` for an immediate int (overflow at -2**46 takes the generic
    /// step) or a float.
    fn neg(&mut self, pc: usize, len: usize, ins: Ins) -> bool {
        if ins.a() * 8 > MAX_SLOT_BYTES {
            return false;
        }
        let slow = self.slow(pc, len);
        let (float, store) = (self.asm.label(), self.asm.label());
        if !self.load(X0, Operand::R(ins.d())) {
            return false;
        }
        self.asm.tag(X2, X0);
        self.asm.cmp_tag(X2, INT_HI);
        self.asm.b_cond(Cond::Lo, float);
        self.asm.b_cond(Cond::Ne, slow);
        self.asm.put(a::neg(X, true, X3, X0, Shift::Lsl, 17));
        self.asm.b_cond(Cond::Vs, slow);
        self.asm.box_shifted(X3, X2);
        self.asm.b(Target::Label(store));
        self.asm.bind(float);
        self.asm.put(a::logical_imm(Logic::Eor, X, X3, X0, 1 << 63));
        self.asm.bind(store);
        self.asm.str(X3, BASE, ins.a() as i64 * 8);
        true
    }

    /// `UNPACK`: `R[A..A+C] = R[B]` for an exact tuple or list of exactly C items.
    fn unpack(&mut self, pc: usize, len: usize, ins: Ins) -> bool {
        let (dest, count) = (ins.a(), ins.c());
        if (dest + count) * 8 > MAX_SLOT_BYTES || count > 16 {
            return false;
        }
        let slow = self.slow(pc, len);
        let (list, copy) = (self.asm.label(), self.asm.label());
        if !self.load(X0, Operand::R(ins.b())) {
            return false;
        }
        self.asm.tag(X2, X0);
        self.asm
            .put(a::logical_imm(Logic::And, X, X3, X0, Value::PAYLOAD_MASK));
        self.asm.cmp_tag(X2, TUPLE_HI);
        self.asm.b_cond(Cond::Ne, list);
        self.asm.ldr(X4, X3, TUPLE_LEN);
        self.asm.put(a::cmp_imm(X, X4, count as u32, false));
        self.asm.b_cond(Cond::Ne, slow);
        self.asm.add_const(X5, X3, TUPLE_ITEMS);
        self.asm.b(Target::Label(copy));
        self.asm.bind(list);
        self.asm.cmp_tag(X2, LIST_HI);
        self.asm.b_cond(Cond::Ne, slow);
        self.asm.ldr(X4, X3, LIST_LEN);
        self.asm.put(a::cmp_imm(X, X4, count as u32, false));
        self.asm.b_cond(Cond::Ne, slow);
        self.asm.ldr(X5, X3, LIST_ITEMS);
        self.asm.bind(copy);
        for index in 0..count {
            self.asm.ldr(X6, X5, index as i64 * 8);
            self.asm.str(X6, BASE, (dest + index) as i64 * 8);
        }
        true
    }

    /// Python `BOOL`/`NOT`, using the same exact-type checks as a conditional branch.
    fn truth_value(&mut self, pc: usize, len: usize, ins: Ins, negate: bool) -> bool {
        if ins.a() * 8 > MAX_SLOT_BYTES || !self.load(X0, Operand::R(ins.d())) {
            return false;
        }
        let slow = self.slow(pc, len);
        self.bool_result(ins.a(), |this, yes, no| {
            let (truthy, falsy) = if negate { (no, yes) } else { (yes, no) };
            this.truth(truthy, falsy, slow);
        });
        true
    }

    /// Unary plus preserves exact ints and floats, but converts bools to ints. Inverting the
    /// payload of an immediate int cannot overflow it. Other types keep their protocol.
    fn pos_or_invert(&mut self, pc: usize, len: usize, ins: Ins, invert: bool) -> bool {
        if ins.a() * 8 > MAX_SLOT_BYTES || !self.load(X0, Operand::R(ins.d())) {
            return false;
        }
        let slow = self.slow(pc, len);
        self.asm.tag(X2, X0);
        self.asm.cmp_tag(X2, INT_HI);
        if invert {
            self.asm.b_cond(Cond::Ne, slow);
            self.asm.put(a::logical_imm(Logic::Eor, X, X0, X0, Value::PAYLOAD_MASK));
        } else {
            let store = self.asm.label();
            self.asm.b_cond(Cond::Ls, store);
            self.asm.cmp_tag(X2, BIGINT_HI);
            self.asm.b_cond(Cond::Eq, store);
            self.asm.cmp_tag(X2, BOOL_HI);
            self.asm.b_cond(Cond::Ne, slow);
            self.asm.put(a::logical_imm(Logic::Eor, X, X0, X0, FALSE ^ (INT_HI << 47)));
            self.asm.bind(store);
        }
        self.asm.str(X0, BASE, ins.a() as i64 * 8);
        true
    }

    /// Leaves in `x7` the items and in `x6` the length of the exact list (or, with `tuples`,
    /// tuple) in `x0`, and in `x3` the in-range position the immediate int in `x1` selects
    /// (a negative index counts from the end once); else `slow`.
    fn sequence_index(&mut self, tuples: bool, slow: Label) {
        let (found, tuple) = (self.asm.label(), self.asm.label());
        self.asm.tag(X2, X1);
        self.asm.cmp_tag(X2, INT_HI);
        self.asm.b_cond(Cond::Ne, slow);
        self.asm.sext(X3, X1);
        self.asm.tag(X4, X0);
        self.asm
            .put(a::logical_imm(Logic::And, X, X5, X0, Value::PAYLOAD_MASK));
        self.asm.cmp_tag(X4, LIST_HI);
        self.asm.b_cond(Cond::Ne, if tuples { tuple } else { slow });
        self.asm.ldr(X6, X5, LIST_LEN);
        self.asm.ldr(X7, X5, LIST_ITEMS);
        self.asm.b(Target::Label(found));
        self.asm.bind(tuple);
        if tuples {
            self.asm.cmp_tag(X4, TUPLE_HI);
            self.asm.b_cond(Cond::Ne, slow);
            self.asm.ldr(X6, X5, TUPLE_LEN);
            self.asm.add_const(X7, X5, TUPLE_ITEMS);
        }
        self.asm.bind(found);
        // index + (len if index < 0): a negative result fails the unsigned bounds check.
        self.asm
            .put(a::add_shifted(AddSub::Add, X, X8, X3, X6, Shift::Lsl, 0));
        self.asm.put(a::cmp_imm(X, X3, 0, false));
        self.asm
            .put(a::cond_select(a::CondSel::Csel, X, X3, X8, X3, Cond::Lt));
        self.asm.put(a::cmp(X, X3, X6, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Hs, slow);
    }

    /// `GET_ITEM` (and its list/tuple forms), `GET_ITEM_K`: an exact list or tuple indexed by
    /// an immediate int.
    fn get_item(&mut self, pc: usize, len: usize, ins: Ins, key: Operand) -> bool {
        if ins.a() * 8 > MAX_SLOT_BYTES || len != 2 {
            return false;
        }
        // A constant str key indexes a dict; another constant that is no int (a slice)
        // always misses: the generic step.
        if let Some(value) = self.constant(key) {
            let tag = value.to_bits() >> 47;
            if tag == STR_HI {
                return self.cached_access(pc, len, ins, Op::GET_ITEM_K);
            }
            if tag != INT_HI {
                return false;
            }
        }
        let slow = self.slow(pc, len);
        if !self.load(X0, Operand::R(ins.b())) || !self.load(X1, key) {
            return false;
        }
        let string = self.asm.label();
        self.asm.tag(X4, X0);
        self.asm.cmp_tag(X4, STR_HI);
        self.asm.b_cond(Cond::Eq, string);
        self.sequence_index(true, slow);
        self.asm.put(a::ldst(
            IntMem::LdrX,
            X8,
            Addr::Index(X7, X3, IndexExt::Lsl, true),
        ));
        self.asm.str(X8, BASE, ins.a() as i64 * 8);
        // An exact, inline, one-byte-wide str: the runtime's shared one-character string
        // (`string::char_at`); a character without one takes the generic step.
        let next = self.pcs[pc + len];
        let section = core::mem::replace(&mut self.asm.section, Section::Cold);
        self.asm.bind(string);
        self.asm.tag(X2, X1);
        self.asm.cmp_tag(X2, INT_HI);
        self.asm.b_cond(Cond::Ne, slow);
        self.asm.sext(X3, X1);
        self.asm
            .put(a::logical_imm(Logic::And, X, X5, X0, Value::PAYLOAD_MASK));
        self.asm.mem(IntMem::LdrW, X9, X5, STR_STATE);
        self.asm.put(a::tst_imm(W, X9, u64::from(Str::PREFIX_FLAG)));
        self.asm.b_cond(Cond::Ne, slow);
        self.asm.put(a::logical_imm(Logic::And, W, X9, X9, 7));
        self.asm.put(a::cmp_imm(W, X9, 1, false));
        self.asm.b_cond(Cond::Hi, slow);
        self.asm.ldr(X6, X5, STR_LENGTH);
        self.asm
            .put(a::add_shifted(AddSub::Add, X, X8, X3, X6, Shift::Lsl, 0));
        self.asm.put(a::cmp_imm(X, X3, 0, false));
        self.asm
            .put(a::cond_select(a::CondSel::Csel, X, X3, X8, X3, Cond::Lt));
        self.asm.put(a::cmp(X, X3, X6, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Hs, slow);
        self.asm.add_const(X8, X5, STR_DATA);
        self.asm.put(a::ldst(
            IntMem::Ldrb,
            X8,
            Addr::Index(X8, X3, IndexExt::Lsl, false),
        ));
        self.asm.add_const(X9, INTERP, INTERP_LATIN1);
        self.asm.put(a::ldst(
            IntMem::LdrX,
            X10,
            Addr::Index(X9, X8, IndexExt::Lsl, true),
        ));
        self.asm.imm(X17, UNBOUND);
        self.asm.put(a::cmp(X, X10, X17, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Eq, slow);
        self.asm.str(X10, BASE, ins.a() as i64 * 8);
        self.asm.b(Target::Label(next));
        self.asm.section = section;
        true
    }

    /// `GET_ITEM_DICT`: `R[A] = R[B][key]` for an exact
    /// dict. The first probe runs inline as `dict::probe_first` (an immediate int or a str
    /// with its hash cached, a one-byte index table, the identical key in the first slot);
    /// anything else (a dict subclass instance too) asks [`dict_item`] (no Python, no
    /// allocation, so nothing is published), and a miss there takes the generic step.
    fn get_dict(&mut self, pc: usize, len: usize, ins: Ins, key: Operand) -> bool {
        if ins.a() * 8 > MAX_SLOT_BYTES || len != 2 {
            return false;
        }
        let slow = self.slow(pc, len);
        if !self.load(X1, Operand::R(ins.b())) || !self.load(X2, key) {
            return false;
        }
        let (string, hashed, general, compare) = (
            self.asm.label(),
            self.asm.label(),
            self.asm.label(),
            self.asm.label(),
        );
        let (helper, done) = (self.asm.label(), self.asm.label());
        self.dict_guard(X1, helper);
        // The hash in `x4`.
        self.asm.tag(X5, X2);
        self.asm.cmp_tag(X5, INT_HI);
        self.asm.b_cond(Cond::Ne, string);
        self.asm.sext(X4, X2);
        self.asm.b(Target::Label(hashed));
        self.asm.bind(string);
        self.asm.cmp_tag(X5, STR_HI);
        self.asm.b_cond(Cond::Ne, helper);
        self.asm
            .put(a::logical_imm(Logic::And, X, X6, X2, Value::PAYLOAD_MASK));
        self.asm.ldr(X4, X6, STR_HASH);
        self.asm.bind(hashed);
        self.asm.put(a::cmn_imm(X, X4, 1, false));
        self.asm.b_cond(Cond::Eq, helper);
        // The first slot of a one-byte index table.
        self.asm
            .put(a::logical_imm(Logic::And, X, X6, X1, Value::PAYLOAD_MASK));
        self.asm.mem(IntMem::Ldrb, X11, X6, DICT_MODE);
        self.asm.tbz(true, X11, objects::dict::MODE_INLINE.trailing_zeros(), helper);
        self.asm.tbz(true, X11, objects::dict::MODE_DETACHED.trailing_zeros(), helper);
        self.asm.ldr(X7, X6, DICT_SLOTS);
        self.asm.put(a::add_imm(AddSub::Sub, X, X8, X7, 1, false));
        self.asm
            .put(a::cmp_imm(X, X8, (DICT_BYTE_SLOTS - 1) as u32, false));
        self.asm.b_cond(Cond::Hi, helper);
        self.asm
            .put(a::logical_reg(Logic::And, X, X8, X8, X4, Shift::Lsl, 0));
        self.asm.ldr(X9, X6, DICT_INDICES);
        self.asm.put(a::ldst(
            IntMem::Ldrb,
            X9,
            Addr::Index(X9, X8, IndexExt::Lsl, false),
        ));
        self.asm.put(a::cmp_imm(W, X9, DICT_BYTE_SENTINEL, false));
        self.asm.b_cond(Cond::Hs, helper);
        self.asm.ldr(X10, X6, DICT_ENTRIES);
        self.asm.tbz(true, X11, 0, general);
        // Compact entries: key, value.
        self.asm
            .put(a::add_shifted(AddSub::Add, X, X10, X10, X9, Shift::Lsl, 4));
        self.asm.b(Target::Label(compare));
        // General entries: hash, key, value.
        self.asm.bind(general);
        self.asm
            .put(a::add_shifted(AddSub::Add, X, X12, X9, X9, Shift::Lsl, 1));
        self.asm
            .put(a::add_shifted(AddSub::Add, X, X10, X10, X12, Shift::Lsl, 3));
        self.asm.put(a::add_imm(AddSub::Add, X, X10, X10, 8, false));
        self.asm.bind(compare);
        self.asm.ldr(X12, X10, 0);
        self.asm.put(a::cmp(X, X12, X2, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Ne, helper);
        self.asm.ldr(X0, X10, 8);
        self.asm.bind(done);
        self.asm.str(X0, BASE, ins.a() as i64 * 8);
        let section = core::mem::replace(&mut self.asm.section, Section::Cold);
        self.asm.bind(helper);
        self.asm.mov(X0, TH);
        let probe: unsafe extern "C" fn(*mut Thread, Value, Value) -> u64 = dict_item;
        self.asm.imm(X16, (probe as usize) as u64);
        self.asm.put(a::branch_reg(BranchReg::Blr, X16));
        self.missing_slow(slow);
        self.asm.b(Target::Label(done));
        self.asm.section = section;
        true
    }

    /// `SET_ITEM_DICT`: `R[B][R[C]] = R[A]` for a dict through [`dict_store`] with the
    /// instruction published; another receiver or a key that needs Python takes the generic
    /// step.
    fn set_dict(&mut self, pc: usize, len: usize, ins: Ins) -> bool {
        if ins.a() * 8 > MAX_SLOT_BYTES || len != 2 {
            return false;
        }
        let slow = self.slow(pc, len);
        if !self.load(X9, Operand::R(ins.b()))
            || !self.load(X10, Operand::R(ins.c()))
            || !self.load(X11, Operand::R(ins.a()))
        {
            return false;
        }
        let helper: unsafe extern "C" fn(*mut Thread, Value, Value, Value) -> u64 = dict_store;
        let args = [Arg::Reg(X9), Arg::Reg(X10), Arg::Reg(X11)];
        self.call_published(pc, len, helper as usize, &args, None, false);
        self.missing_slow(slow);
        true
    }

    /// `DEL_ITEM`: `del R[A][R[B]]` for an exact dict holding the key, through
    /// [`dict_remove`] with the instruction published; anything else takes the generic step.
    fn del_item(&mut self, pc: usize, len: usize, ins: Ins) -> bool {
        if len != 2 {
            return false;
        }
        let slow = self.slow(pc, len);
        if !self.load(X9, Operand::R(ins.a())) || !self.load(X10, Operand::R(ins.b())) {
            return false;
        }
        self.dict_guard(X9, slow);
        let helper: unsafe extern "C" fn(*mut Thread, Value, Value) -> u64 = dict_remove;
        let args = [Arg::Reg(X9), Arg::Reg(X10)];
        self.call_published(pc, len, helper as usize, &args, None, false);
        self.missing_slow(slow);
        true
    }

    /// Branches to `slow` unless `value` is an exact dict (clobbers `x3`).
    fn dict_guard(&mut self, value: Gpr, slow: Label) {
        self.asm.tag(X3, value);
        self.asm.cmp_tag(X3, DICT_HI);
        self.asm.b_cond(Cond::Ne, slow);
    }

    /// Branches to `slow` when a helper's result in `x0` is `MISSING`.
    fn missing_slow(&mut self, slow: Label) {
        self.asm.imm(X16, Value::MISSING.to_bits());
        self.asm.put(a::cmp(X, X0, X16, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Eq, slow);
    }



    /// `SET_ITEM` (and `SET_ITEM_LIST_INT`): `R[B][R[C]] = R[A]` into an exact, unsorted
    /// list at an in-range immediate index, when the write is a leaf.
    fn set_item(&mut self, pc: usize, len: usize, ins: Ins, key: Operand) -> bool {
        if ins.a() * 8 > MAX_SLOT_BYTES || len != 2 {
            return false;
        }
        if let Some(value) = self.constant(key) {
            if value.is_str() {
                return self.cached_access(pc, len, ins, Op::SET_ITEM_K);
            }
            if !value.is_int() {
                return false;
            }
        }
        let slow = self.slow(pc, len);
        if !self.load(X0, Operand::R(ins.b())) || !self.load(X1, key) {
            return false;
        }
        self.sequence_index(false, slow);
        self.asm.mem(IntMem::LdrW, X9, X5, HDR_AUX);
        self.asm.cbz(true, W, X9, slow);
        self.asm.mem(IntMem::Ldrb, X9, X5, LIST_SORTING);
        self.asm.cbz(true, W, X9, slow);
        self.asm.ldr(X10, BASE, ins.a() as i64 * 8);
        self.asm.guard_indexed_store(X5, X10, X3, slow);
        self.asm.put(a::ldst(
            IntMem::StrX,
            X10,
            Addr::Index(X7, X3, IndexExt::Lsl, true),
        ));
        true
    }

    /// Loads the iterator in `R[source]` into `x0` and its address into `x1`, branching to
    /// `slow` unless it is a heap object of the type at `ty`.
    fn iterator_of(&mut self, source: usize, ty: usize, slow: Label) -> bool {
        if !self.load(X0, Operand::R(source)) {
            return false;
        }
        self.asm.tag(X1, X0);
        self.asm.cmp_tag(X1, HEAP_HI);
        self.asm.b_cond(Cond::Lo, slow);
        self.asm
            .put(a::logical_imm(Logic::And, X, X1, X0, Value::PAYLOAD_MASK));
        self.asm.ldr(X2, X1, HDR_TY);
        self.asm.imm(X16, ty as u64);
        self.asm.put(a::cmp(X, X2, X16, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Ne, slow);
        true
    }

    /// The loop target of an `ITER_NEXT` form at `pc` and its destination's offset.
    fn iter_target(&self, pc: usize, len: usize, ins: Ins) -> Option<(usize, i64)> {
        if len != 2 || ins.a() * 8 > MAX_SLOT_BYTES {
            return None;
        }
        let displacement = self.input.canon[pc + 1].x_displacement();
        Some((self.target(pc, len, displacement)?, ins.a() as i64 * 8))
    }

    /// `CLEAR`: `D` slots from `R[A]` become `UNBOUND`.
    fn clear(&mut self, ins: Ins) -> bool {
        let (first, count) = (ins.a(), ins.d());
        if (first + count) * 8 > MAX_SLOT_BYTES || count > 32 {
            return false;
        }
        self.asm.imm(X0, UNBOUND);
        for slot in first..first + count {
            self.asm.str(X0, BASE, slot as i64 * 8);
        }
        true
    }

    /// `LIST_APPEND`: `R[A].append(R[D])` into an exact, unsorted list: a leaf store with
    /// room, [`list_append`] when the list grows.
    fn list_append(&mut self, pc: usize, len: usize, ins: Ins) -> bool {
        if ins.a() * 8 > MAX_SLOT_BYTES || ins.d() * 8 > MAX_SLOT_BYTES {
            return false;
        }
        let slow = self.slow(pc, len);
        self.asm.ldr(X0, BASE, ins.a() as i64 * 8);
        self.asm.ldr(X7, BASE, ins.d() as i64 * 8);
        self.append(pc, len, slow, None);
        true
    }

    /// `x0.append(x7)` for an exact list `x0` that is not being sorted: a leaf store within
    /// the capacity (unless the store needs the barrier), else [`list_append`] with the
    /// instruction at `pc` published (its `None` result to `R[dest]`, if given). Anything else
    /// goes to `slow`.
    fn append(&mut self, pc: usize, len: usize, slow: Label, dest: Option<usize>) {
        self.asm.tag(X2, X0);
        self.asm.cmp_tag(X2, LIST_HI);
        self.asm.b_cond(Cond::Ne, slow);
        self.asm
            .put(a::logical_imm(Logic::And, X, X3, X0, Value::PAYLOAD_MASK));
        self.asm.mem(IntMem::Ldrb, X9, X3, LIST_SORTING);
        self.asm.cbz(true, W, X9, slow);
        let (grow, done) = (self.asm.label(), self.asm.label());
        self.asm.ldr(X4, X3, LIST_LEN);
        self.asm.ldr(X5, X3, LIST_CAP);
        self.asm.put(a::cmp(X, X4, X5, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Hs, grow);
        self.asm.ldr(X6, X3, LIST_ITEMS);
        self.asm.guard_indexed_store(X3, X7, X4, slow);
        self.asm.put(a::ldst(
            IntMem::StrX,
            X7,
            Addr::Index(X6, X4, IndexExt::Lsl, true),
        ));
        self.asm.put(a::add_imm(AddSub::Add, X, X4, X4, 1, false));
        self.asm.str(X4, X3, LIST_LEN);
        self.asm.bind(done);
        let section = core::mem::replace(&mut self.asm.section, Section::Cold);
        self.asm.bind(grow);
        let helper: unsafe extern "C" fn(*mut Thread, Value, Value) -> u64 = list_append;
        self.call_published(
            pc,
            len,
            helper as usize,
            &[Arg::Reg(X0), Arg::Reg(X7)],
            dest,
            true,
        );
        self.asm.b(Target::Label(done));
        self.asm.section = section;
    }

    /// Calls the C helper at `helper` with TH and `args` (in `x1`.. ; register arguments are
    /// none of `x1`..`x4`) and the instruction at `pc` published as the interpreter's `slow!`
    /// publishes it: `ERR` leaves with `EXIT_RAISE` at the instruction; the result goes to
    /// `R[dest]`, if given; then, with `allowed`, a call that switched the tier off continues
    /// in the interpreter after the instruction (without, the result stays in `x0` and the
    /// caller finishes the instruction).
    fn call_published(
        &mut self,
        pc: usize,
        len: usize,
        helper: usize,
        args: &[Arg],
        dest: Option<usize>,
        allowed: bool,
    ) {
        self.asm.add_const(X17, KBASE, self.delta(pc));
        self.asm.put(a::ldst_pair(
            PairOp::StpX,
            X17,
            BASE,
            PairAddr::Offset(TH, TH_PC),
        ));
        for (&target, &arg) in [X1, X2, X3, X4].iter().zip(args).rev() {
            match arg {
                Arg::Reg(source) => self.asm.mov(target, source),
                Arg::Slot(slot) => self.asm.add_const(target, BASE, slot as i64 * 8),
                Arg::Imm(value) => self.asm.imm(target, value),
            }
        }
        self.asm.mov(X0, TH);
        self.asm.imm(X16, helper as u64);
        self.asm.put(a::branch_reg(BranchReg::Blr, X16));
        let (raise, off) = (self.to_raise, self.asm.label());
        self.asm.imm(X16, Value::ERR.to_bits());
        self.asm.put(a::cmp(X, X0, X16, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Eq, raise);
        if let Some(dest) = dest {
            self.asm.str(X0, BASE, dest as i64 * 8);
        }
        if allowed {
            self.asm.mem(IntMem::Ldrb, X17, TH, ALLOWED);
            self.asm.cbz(false, W, X17, off);
        }
        // Already out of line (a slow path): the exits below follow in the same section, so
        // the call's continuation jumps over them.
        let cont = self.asm.label();
        let cold = self.asm.section == Section::Cold;
        if cold {
            self.asm.b(Target::Label(cont));
        }
        let section = core::mem::replace(&mut self.asm.section, Section::Cold);
        self.asm.bind(off);
        self.asm.add_const(X0, KBASE, self.delta(pc + len));
        self.asm.b(Target::Label(self.to_continue));
        self.asm.section = section;
        if cold {
            self.asm.bind(cont);
        }
    }

    /// `GET_ITER` of an exact list, tuple, str or dict or a `range`: [`get_iter`] (the
    /// interpreter's generic path for builtin iterables) with the instruction published; a
    /// generator is its own iterator; anything else takes the generic step.
    fn get_iter(&mut self, pc: usize, len: usize, ins: Ins) -> bool {
        if self.input.code.has_flags(compiler::CodeFlags::JS) {
            return false;
        }
        let (dest, source) = (ins.a(), ins.d());
        if len != 2 || dest * 8 > MAX_SLOT_BYTES || source * 8 > MAX_SLOT_BYTES {
            return false;
        }
        let slow = self.slow(pc, len);
        let call = self.asm.label();
        self.asm.ldr(X0, BASE, source as i64 * 8);
        self.asm.tag(X2, X0);
        for tag in [LIST_HI, TUPLE_HI, STR_HI, DICT_HI] {
            self.asm.cmp_tag(X2, tag);
            self.asm.b_cond(Cond::Eq, call);
        }
        self.asm.cmp_tag(X2, HEAP_HI);
        self.asm.b_cond(Cond::Lo, slow);
        self.asm
            .put(a::logical_imm(Logic::And, X, X3, X0, Value::PAYLOAD_MASK));
        self.asm.ldr(X4, X3, HDR_TY);
        let itself = self.asm.label();
        self.asm.imm(X16, self.input.generator as u64);
        self.asm.put(a::cmp(X, X4, X16, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Eq, itself);
        self.asm.imm(X16, self.input.range as u64);
        self.asm.put(a::cmp(X, X4, X16, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Ne, slow);
        self.asm.bind(call);
        let helper: unsafe extern "C" fn(*mut Thread, Value) -> u64 = get_iter;
        self.call_published(pc, len, helper as usize, &[Arg::Reg(X0)], Some(dest), true);
        let done = self.asm.label();
        self.asm.b(Target::Label(done));
        self.asm.bind(itself);
        self.asm.str(X0, BASE, dest as i64 * 8);
        self.asm.bind(done);
        true
    }

    /// `ITER_NEXT_LIST` (`seqiter::list_next`) or, with `tuple`, `ITER_NEXT_TUPLE`
    /// (`seqiter::tuple_next`): the next item of an exact list or tuple iterator.
    fn iter_list(&mut self, pc: usize, len: usize, ins: Ins, tuple: bool) -> bool {
        let Some((target, dest)) = self.iter_target(pc, len, ins) else {
            return false;
        };
        let slow = self.slow(pc, len);
        let taken = self.taken(pc, target);
        let next = self.pcs[pc + len];
        let end = self.asm.label();
        let ty = if tuple {
            self.input.tuple_iterator
        } else {
            self.input.list_iterator
        };
        if !self.iterator_of(ins.b(), ty, slow) {
            return false;
        }
        self.asm.ldr(X3, X1, SEQ_SOURCE);
        self.asm.imm(X16, NONE);
        self.asm.put(a::cmp(X, X3, X16, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Eq, next);
        self.asm.ldr(X4, X1, SEQ_INDEX);
        self.asm.put(a::cmn_imm(X, X4, 1, false));
        self.asm.b_cond(Cond::Eq, next);
        self.asm
            .put(a::logical_imm(Logic::And, X, X5, X3, Value::PAYLOAD_MASK));
        self.asm
            .ldr(X6, X5, if tuple { TUPLE_LEN } else { LIST_LEN });
        self.asm.put(a::cmp(X, X4, X6, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Hs, end);
        if tuple {
            self.asm.add_const(X7, X5, TUPLE_ITEMS);
        } else {
            self.asm.ldr(X7, X5, LIST_ITEMS);
        }
        self.asm.put(a::ldst(
            IntMem::LdrX,
            X8,
            Addr::Index(X7, X4, IndexExt::Lsl, true),
        ));
        self.asm.put(a::add_imm(AddSub::Add, X, X4, X4, 1, false));
        self.asm.str(X4, X1, SEQ_INDEX);
        self.asm.str(X8, BASE, dest);
        self.asm.b(Target::Label(taken));
        // Past the end: the iterator records its exhaustion (no barrier: `None` is no
        // reference).
        let section = core::mem::replace(&mut self.asm.section, Section::Cold);
        self.asm.bind(end);
        self.asm.str(X16, X1, SEQ_SOURCE);
        self.asm.b(Target::Label(next));
        self.asm.section = section;
        true
    }

    /// `ITER_NEXT_STR` (`seqiter::str_next`): the next character of a str iterator over an
    /// exact, inline, one-byte-wide string, as the runtime's shared one-character string;
    /// a character without one, another string or iterator take the generic step.
    fn iter_str(&mut self, pc: usize, len: usize, ins: Ins) -> bool {
        let Some((target, dest)) = self.iter_target(pc, len, ins) else {
            return false;
        };
        let slow = self.slow(pc, len);
        let taken = self.taken(pc, target);
        let next = self.pcs[pc + len];
        let (end, typed) = (self.asm.label(), self.asm.label());
        if !self.load(X0, Operand::R(ins.b())) {
            return false;
        }
        self.asm.tag(X1, X0);
        self.asm.cmp_tag(X1, HEAP_HI);
        self.asm.b_cond(Cond::Lo, slow);
        self.asm
            .put(a::logical_imm(Logic::And, X, X1, X0, Value::PAYLOAD_MASK));
        self.asm.ldr(X2, X1, HDR_TY);
        let (ascii, wide) = self.input.str_iterators;
        self.asm.imm(X16, ascii as u64);
        self.asm.put(a::cmp(X, X2, X16, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Eq, typed);
        self.asm.imm(X16, wide as u64);
        self.asm.put(a::cmp(X, X2, X16, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Ne, slow);
        self.asm.bind(typed);
        self.asm.ldr(X3, X1, SEQ_SOURCE);
        self.asm.imm(X16, NONE);
        self.asm.put(a::cmp(X, X3, X16, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Eq, next);
        self.asm.ldr(X4, X1, SEQ_INDEX);
        self.asm.put(a::cmn_imm(X, X4, 1, false));
        self.asm.b_cond(Cond::Eq, next);
        self.asm.tag(X5, X3);
        self.asm.cmp_tag(X5, STR_HI);
        self.asm.b_cond(Cond::Ne, slow);
        self.asm
            .put(a::logical_imm(Logic::And, X, X5, X3, Value::PAYLOAD_MASK));
        self.asm.mem(IntMem::LdrW, X6, X5, STR_STATE);
        self.asm.put(a::tst_imm(W, X6, u64::from(Str::PREFIX_FLAG)));
        self.asm.b_cond(Cond::Ne, slow);
        self.asm.put(a::logical_imm(Logic::And, W, X6, X6, 7));
        self.asm.put(a::cmp_imm(W, X6, 1, false));
        self.asm.b_cond(Cond::Hi, slow);
        self.asm.ldr(X7, X5, STR_LENGTH);
        self.asm.put(a::cmp(X, X4, X7, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Hs, end);
        self.asm.add_const(X8, X5, STR_DATA);
        self.asm.put(a::ldst(
            IntMem::Ldrb,
            X8,
            Addr::Index(X8, X4, IndexExt::Lsl, false),
        ));
        self.asm.add_const(X9, INTERP, INTERP_LATIN1);
        self.asm.put(a::ldst(
            IntMem::LdrX,
            X10,
            Addr::Index(X9, X8, IndexExt::Lsl, true),
        ));
        self.asm.imm(X17, UNBOUND);
        self.asm.put(a::cmp(X, X10, X17, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Eq, slow);
        self.asm.put(a::add_imm(AddSub::Add, X, X4, X4, 1, false));
        self.asm.str(X4, X1, SEQ_INDEX);
        self.asm.str(X10, BASE, dest);
        self.asm.b(Target::Label(taken));
        // Past the end: the iterator drops its string (no barrier: `None` is no reference).
        let section = core::mem::replace(&mut self.asm.section, Section::Cold);
        self.asm.bind(end);
        self.asm.str(X16, X1, SEQ_SOURCE);
        self.asm.b(Target::Label(next));
        self.asm.section = section;
        true
    }

    /// `ITER_NEXT_RANGE`: the next value of a range iterator whose state and next step are
    /// immediate ints (`range::try_next_small`).
    fn iter_range(&mut self, pc: usize, len: usize, ins: Ins) -> bool {
        let Some((target, dest)) = self.iter_target(pc, len, ins) else {
            return false;
        };
        let slow = self.slow(pc, len);
        let taken = self.taken(pc, target);
        let next = self.pcs[pc + len];
        if !self.iterator_of(ins.b(), self.input.range_iterator, slow) {
            return false;
        }
        self.asm.put(a::ldst_pair(
            PairOp::LdpX,
            X3,
            X4,
            PairAddr::Offset(X1, RANGE_CURRENT),
        ));
        self.asm.ldr(X5, X1, RANGE_REMAINING);
        self.asm.tag(X8, X4);
        self.asm.tag(X6, X5);
        // Step and current must have the same tag, and it (and remaining) must be int.
        self.asm.put(a::cmp(X, X8, X3, Shift::Asr, 47));
        self.asm.and_cmp_tag(X8, INT_HI);
        self.asm.and_cmp_tag(X6, INT_HI);
        self.asm.b_cond(Cond::Ne, slow);
        // The remaining count, shifted to the top: negative takes the generic step, zero is
        // exhaustion (nothing changes).
        self.asm.put(a::shift_imm(Shift::Lsl, X, X6, X5, 17));
        self.asm.tbz(true, X6, 63, slow);
        self.asm.cbz(false, X, X6, next);
        self.asm.put(a::shift_imm(Shift::Lsl, X, X7, X3, 17));
        self.asm
            .put(a::add_shifted(AddSub::Adds, X, X7, X7, X4, Shift::Lsl, 17));
        self.asm.b_cond(Cond::Vs, slow);
        self.asm.box_shifted(X7, X8);
        self.asm.str(X7, X1, RANGE_CURRENT);
        // A positive immediate count minus one never borrows into the tag.
        self.asm.put(a::add_imm(AddSub::Sub, X, X5, X5, 1, false));
        self.asm.str(X5, X1, RANGE_REMAINING);
        self.asm.str(X3, BASE, dest);
        self.asm.b(Target::Label(taken));
        true
    }

    /// `ITER_NEXT_GEN`: an exact generator that is created or suspended, with at most
    /// `LEAF_SLOTS` image slots, is resumed as `generator::resume_from_iter` does (its `GEN`
    /// frame pushed above this frame's top with `INFO_ITER_RESUMER`, the image copied, its
    /// handled-exception entry linked), and the transfer continues at its resume point; a
    /// finished one exhausts the loop; anything else takes the generic step.
    fn iter_gen(&mut self, pc: usize, len: usize, ins: Ins) -> bool {
        if !super::plan::python_iter_resume(&self.input) { return false; }
        if self.iter_target(pc, len, ins).is_none() {
            return false;
        }
        let top = ((self.input.code.framesize() + abi::FRAME_HEADER_SLOTS) * 8) as i64;
        if ins.b() * 8 > MAX_SLOT_BYTES || top >= 1 << 24 {
            return false;
        }
        let slow = self.slow(pc, len);
        let next = self.pcs[pc + len];
        if !self.iterator_of(ins.b(), self.input.generator, slow) {
            return false;
        }
        // x1 = the object.
        self.asm.mem(IntMem::Ldrb, X2, X1, GEN_STATE);
        self.asm
            .put(a::cmp_imm(W, X2, u32::from(GEN_FINISHED), false));
        self.asm.b_cond(Cond::Eq, next);
        self.asm
            .put(a::cmp_imm(W, X2, u32::from(GEN_SUSPENDED), false));
        self.asm.b_cond(Cond::Hi, slow);
        let flags = vm::generator::INFO_ITER_RESUMER;
        self.resume_gen(pc, len, ins.a(), flags, None, slow);
        true
    }

    /// Resume a direct async-for delegate only after the VM validated the site's
    /// `LOAD_NONE; SEND; YIELD` layout. A miss precedes all frame or flag writes.
    fn async_next(&mut self, pc: usize, len: usize, ins: Ins) -> bool {
        let Some(fusion) = async_fusion(self.input, pc, len, ins) else { return false };
        if (ins.a() + 1) * 8 > MAX_SLOT_BYTES
            || (self.input.code.framesize() + abi::FRAME_HEADER_SLOTS) * 8 >= 1 << 24
        {
            return false;
        }
        let slow = self.slow(pc, len);
        self.asm.mem(IntMem::LdrW, X2, TH, TH_POLL);
        self.asm.cbz(true, W, X2, slow);
        self.asm.imm(X16, fusion as u64);
        self.asm.mem(IntMem::Ldrb, X2, X16, 0);
        self.asm.put(a::cmp_imm(W, X2, 1, false));
        self.asm.b_cond(Cond::Ne, slow);
        if !self.iterator_of(ins.b(), self.input.async_generator, slow) {
            return false;
        }
        self.asm.mem(IntMem::Ldrb, X2, X1, GEN_STATE);
        self.asm.put(a::cmp_imm(W, X2, u32::from(GEN_SUSPENDED), false));
        self.asm.b_cond(Cond::Hi, slow);
        self.asm.mem(IntMem::LdrW, X2, X1, GEN_FLAGS);
        self.asm.tbz(true, X2, vm::generator::ASYNC_RUNNING.trailing_zeros(), slow);
        self.asm.tbz(false, X2, vm::generator::ASYNC_HOOKS_INITED.trailing_zeros(), slow);
        self.resume_gen(pc, len + 3, ins.a() + 1, vm::generator::INFO_AITER_RESUMER, None, slow);
        true
    }

    /// `SEND` (`yield from`), as the interpreter's fast variant: with no poll pending, an
    /// exact generator that is suspended, or created with `None` sent, is resumed as
    /// `generator::resume_from_send` does ([`Self::resume_gen`], no `FrameInfo` flags); a
    /// finished one makes `R[A] = None` and jumps; with `None` sent, an exact list or tuple
    /// iterator steps as `iter_cached::exact_sequence_next` (the item to `R[A]`, or `None`
    /// and the jump once exhausted); anything else takes the generic step.
    fn send(&mut self, pc: usize, len: usize, ins: Ins) -> bool {
        let (dest, delegate, sent) = (ins.a(), ins.b(), ins.c());
        let top = ((self.input.code.framesize() + abi::FRAME_HEADER_SLOTS) * 8) as i64;
        let slots = [dest, delegate, sent];
        if len != 2 || slots.iter().any(|&slot| slot * 8 > MAX_SLOT_BYTES) || top >= 1 << 24 {
            return false;
        }
        let displacement = self.input.canon[pc + 1].x_displacement();
        let Some(target) = self.target(pc, len, displacement) else {
            return false;
        };
        let slow = self.slow(pc, len);
        let taken = self.taken(pc, target);
        let next = self.pcs[pc + len];
        let [
            sequence,
            resume,
            finished,
            typed,
            tuple,
            have,
            end,
            exhausted,
        ] = core::array::from_fn(|_| self.asm.label());
        self.asm.mem(IntMem::LdrW, X12, TH, TH_POLL);
        self.asm.cbz(true, W, X12, slow);
        self.asm.ldr(X0, BASE, delegate as i64 * 8);
        self.asm.tag(X1, X0);
        self.asm.cmp_tag(X1, HEAP_HI);
        self.asm.b_cond(Cond::Lo, slow);
        self.asm
            .put(a::logical_imm(Logic::And, X, X1, X0, Value::PAYLOAD_MASK));
        self.asm.ldr(X2, X1, HDR_TY);
        self.asm.imm(X16, self.input.generator as u64);
        self.asm.put(a::cmp(X, X2, X16, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Ne, sequence);
        self.asm.mem(IntMem::Ldrb, X3, X1, GEN_STATE);
        self.asm
            .put(a::cmp_imm(W, X3, u32::from(GEN_SUSPENDED), false));
        self.asm.b_cond(Cond::Eq, resume);
        self.asm
            .put(a::cmp_imm(W, X3, u32::from(GEN_FINISHED), false));
        self.asm.b_cond(Cond::Eq, finished);
        self.asm
            .put(a::cmp_imm(W, X3, u32::from(GEN_RUNNING), false));
        self.asm.b_cond(Cond::Eq, slow);
        // Created: only `None` may be sent.
        self.asm.ldr(X4, BASE, sent as i64 * 8);
        self.asm.imm(X16, NONE);
        self.asm.put(a::cmp(X, X4, X16, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Ne, slow);
        self.asm.bind(resume);
        self.resume_gen(pc, len, dest, 0, Some(sent), slow);
        self.asm.bind(finished);
        self.asm.imm(X4, NONE);
        self.asm.str(X4, BASE, dest as i64 * 8);
        self.asm.b(Target::Label(taken));
        // `yield from` a list or tuple with nothing sent (x2 = the iterator's type).
        self.asm.bind(sequence);
        self.asm.ldr(X4, BASE, sent as i64 * 8);
        self.asm.imm(X16, NONE);
        self.asm.put(a::cmp(X, X4, X16, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Ne, slow);
        self.asm.imm(X17, self.input.list_iterator as u64);
        self.asm.put(a::cmp(X, X2, X17, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Eq, typed);
        self.asm.imm(X17, self.input.tuple_iterator as u64);
        self.asm.put(a::cmp(X, X2, X17, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Ne, slow);
        self.asm.bind(typed);
        self.asm.ldr(X3, X1, SEQ_SOURCE);
        self.asm.put(a::cmp(X, X3, X16, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Eq, exhausted);
        self.asm.ldr(X4, X1, SEQ_INDEX);
        self.asm.put(a::cmn_imm(X, X4, 1, false));
        self.asm.b_cond(Cond::Eq, exhausted);
        self.asm
            .put(a::logical_imm(Logic::And, X, X5, X3, Value::PAYLOAD_MASK));
        self.asm.imm(X17, self.input.list_iterator as u64);
        self.asm.put(a::cmp(X, X2, X17, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Ne, tuple);
        self.asm.ldr(X6, X5, LIST_LEN);
        self.asm.ldr(X7, X5, LIST_ITEMS);
        self.asm.b(Target::Label(have));
        self.asm.bind(tuple);
        self.asm.ldr(X6, X5, TUPLE_LEN);
        self.asm.add_const(X7, X5, TUPLE_ITEMS);
        self.asm.bind(have);
        self.asm.put(a::cmp(X, X4, X6, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Hs, end);
        self.asm.put(a::ldst(
            IntMem::LdrX,
            X8,
            Addr::Index(X7, X4, IndexExt::Lsl, true),
        ));
        self.asm.put(a::add_imm(AddSub::Add, X, X4, X4, 1, false));
        self.asm.str(X4, X1, SEQ_INDEX);
        self.asm.str(X8, BASE, dest as i64 * 8);
        self.asm.b(Target::Label(next));
        // Past the end: the iterator records its exhaustion (no barrier: `None` is no
        // reference); `R[A] = None` and the jump.
        let section = core::mem::replace(&mut self.asm.section, Section::Cold);
        self.asm.bind(end);
        self.asm.imm(X16, NONE);
        self.asm.str(X16, X1, SEQ_SOURCE);
        self.asm.bind(exhausted);
        self.asm.imm(X16, NONE);
        self.asm.str(X16, BASE, dest as i64 * 8);
        self.asm.b(Target::Label(taken));
        self.asm.section = section;
        true
    }

    /// The resume of the created or suspended exact generator in `x1` by the instruction at
    /// `pc` (`len` words), as `generator::resume_in_driver`'s fast variant: at most
    /// `LEAF_SLOTS` image slots (else `slow`), the stack room and the recursion limit, then
    /// its `GEN` frame above this frame's top (`ret_dst`, the `FrameInfo` `flags`, the
    /// image, `R[sent]` or `None` in the send slot, its handled-exception entry linked) and
    /// the transfer to its resume point.
    fn resume_gen(
        &mut self,
        pc: usize,
        len: usize,
        ret_dst: usize,
        flags: u16,
        sent: Option<usize>,
        slow: Label,
    ) {
        let top = ((self.input.code.framesize() + abi::FRAME_HEADER_SLOTS) * 8) as i64;
        let (copy, copied, no_send, high) = (
            self.asm.label(),
            self.asm.label(),
            self.asm.label(),
            self.asm.label(),
        );
        self.asm.mem(IntMem::LdrW, X3, X1, GEN_IMAGE_TOP);
        let leaf = vm::generator::LEAF_SLOTS as u32;
        self.asm.put(a::cmp_imm(W, X3, leaf, false));
        self.asm.b_cond(Cond::Hi, slow);
        // x5 = the new frame's BASE above this frame's top, x6 = its top, x7 = its end.
        self.asm.mem(IntMem::LdrW, X4, X1, GEN_NSLOTS);
        self.asm.add_const(X5, BASE, top);
        self.asm
            .put(a::add_shifted(AddSub::Add, X, X6, X5, X4, Shift::Lsl, 3));
        self.asm
            .add_const(X7, X6, (abi::FRAME_HEADER_SLOTS * 8) as i64);
        self.asm.ldr(X8, TH, TH_STACK_END);
        self.asm.put(a::cmp(X, X7, X8, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Hi, slow);
        self.asm.mem(IntMem::LdrW, X8, TH, TH_DEPTH);
        self.asm.mem(IntMem::LdrW, X9, TH, TH_LIMIT);
        self.asm.put(a::cmp(W, X8, X9, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Hs, slow);
        self.asm.put(a::add_imm(AddSub::Add, W, X8, X8, 1, false));
        self.asm.mem(IntMem::StrW, X8, TH, TH_DEPTH);
        if flags == vm::generator::INFO_AITER_RESUMER {
            // The skipped SEND's two live temporaries must be valid GC roots.
            self.asm.imm(X9, NONE);
            self.asm.str(X9, BASE, (ret_dst - 1) as i64 * 8);
            self.asm.str(X9, BASE, ret_dst as i64 * 8);
            self.asm.mem(IntMem::LdrW, X9, X1, GEN_FLAGS);
            self.asm.put(a::logical_imm(Logic::Orr, W, X9, X9, vm::generator::ASYNC_RUNNING.into()));
            self.asm.mem(IntMem::StrW, X9, X1, GEN_FLAGS);
        }
        // The image's initialised prefix.
        self.asm.cbz(false, W, X3, copied);
        self.asm.add_const(X8, X1, GEN_IMAGE);
        self.asm.mov(X9, X5);
        self.asm.bind(copy);
        self.asm.put(a::ldst(IntMem::LdrX, X10, Addr::Post(X8, 8)));
        self.asm.put(a::ldst(IntMem::StrX, X10, Addr::Post(X9, 8)));
        self.asm.put(a::add_imm(AddSub::Subs, W, X3, X3, 1, false));
        self.asm.b_cond(Cond::Ne, copy);
        self.asm.bind(copied);
        // The sent value (`None` from `next()`).
        self.asm.mem(IntMem::LdrW, X8, X1, GEN_SEND_SLOT);
        self.asm.put(a::cmn_imm(W, X8, 1, false));
        self.asm.b_cond(Cond::Eq, no_send);
        match sent {
            Some(sent) => self.asm.ldr(X9, BASE, sent as i64 * 8),
            None => self.asm.imm(X9, NONE),
        }
        self.asm.put(a::ldst(
            IntMem::StrX,
            X9,
            Addr::Index(X5, X8, IndexExt::Uxtw, true),
        ));
        self.asm.bind(no_send);
        // The header: caller, return word (after the X word, `GEN` kind), function, info.
        self.asm.str(BASE, X5, CALLER_BASE);
        self.asm.add_const(X8, KBASE, self.delta(pc + len));
        self.asm
            .put(a::logical_imm(Logic::Orr, X, X8, X8, RET_GEN as u64));
        self.asm.str(X8, X5, RET);
        self.asm.ldr(X10, X1, GEN_FUNC);
        self.asm.str(X10, X5, FUNC);
        let info = FrameInfo::new(ret_dst as u16, flags, 0)
            .to_value()
            .to_bits();
        self.asm.imm(X8, info);
        self.asm.str(X8, X5, INFO);
        // The object's handled-exception entry on top of the thread's stack.
        self.asm.add_const(X8, X1, GEN_EXC);
        self.asm.ldr(X9, TH, TH_EXC_TOP);
        self.asm.str(X9, X8, EXC_PREVIOUS);
        self.asm.str(X8, TH, TH_EXC_TOP);
        // The high-water mark: the frame's top.
        self.asm.ldr(X9, TH, TH_HIGH_WATER);
        self.asm.put(a::cmp(X, X6, X9, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Ls, high);
        self.asm.str(X6, TH, TH_HIGH_WATER);
        self.asm.bind(high);
        self.asm.imm(X9, u64::from(GEN_RUNNING));
        self.asm.mem(IntMem::Strb, X9, X1, GEN_STATE);
        // The resume point: the function's entry word plus the object's pc.
        self.asm.mem(IntMem::LdrW, X9, X1, GEN_PC);
        self.asm
            .put(a::logical_imm(Logic::And, X, X10, X10, Value::PAYLOAD_MASK));
        self.asm.ldr(X0, X10, FUNC_KBASE);
        self.asm.ldr(X0, X0, K_ENTRY);
        self.asm
            .put(a::add_shifted(AddSub::Add, X, X0, X0, X9, Shift::Lsl, 2));
        self.asm.mov(BASE, X5);
        self.asm.b(Target::Label(self.to_transfer));
    }

    /// `YIELD` in a generator's code: `generator::suspend`'s fast variant for a frame resumed
    /// by an `ITER_NEXT_GEN`, a plain `SEND` or `next()` ([`yield_plan`]: the live slots back
    /// into the image, the resume state, the handled-exception entry unlinked), then the
    /// delivery to the resumer's frame (an `ITER_NEXT_GEN`'s loop body, counting the
    /// consumer's loop as `count_consumer_loop`; after a `SEND` or the call) through the
    /// transfer. Other resumers, a frame object, a watched object, an unregistered object
    /// inside a handler take the generic step.
    fn yield_value(&mut self, pc: usize, len: usize, ins: Ins) -> bool {
        if let Some(plan) = job_yield_plan(self.input.code, pc, len) {
            let slow = self.slow(pc, len);
            self.job_yield::<false>(ins.a(), plan, slow);
            return true;
        }
        let Some(plan) = yield_plan(self.input.code, pc, len) else {
            return false;
        };
        if ins.a() * 8 > MAX_SLOT_BYTES || ins.b() * 8 > MAX_SLOT_BYTES {
            return false;
        }
        let slow = self.slow(pc, len);
        let (resumer, iter, service) = (self.asm.label(), self.asm.label(), self.asm.label());
        let (iterating, calling) = (
            u32::from(vm::generator::INFO_ITER_RESUMER),
            u32::from(vm::generator::INFO_CALL_RESUMER),
        );
        // x1 = the object (slot 0); x2 = the frame's info, w3 = its flags: exactly none, the
        // iterator's or the call's.
        self.asm.ldr(X1, BASE, 0);
        self.asm
            .put(a::logical_imm(Logic::And, X, X1, X1, Value::PAYLOAD_MASK));
        self.asm.ldr(X2, BASE, INFO);
        self.asm.put(a::shift_imm(Shift::Lsr, X, X3, X2, 16));
        self.asm.put(a::logical_imm(Logic::And, X, X3, X3, 0xffff));
        if plan.async_for {
            self.asm.imm(X16, vm::generator::INFO_AITER_RESUMER.into());
            self.asm.put(a::cmp(W, X3, X16, Shift::Lsl, 0));
            self.asm.b_cond(Cond::Ne, slow);
        } else {
            self.asm.put(a::cmp_imm(W, X3, iterating, false));
            self.asm.b_cond(Cond::Eq, resumer);
            self.asm.put(a::cmp_imm(W, X3, calling, false));
            self.asm.b_cond(Cond::Eq, resumer);
            self.asm.cbz(true, W, X3, slow);
        }
        self.asm.bind(resumer);
        self.asm.ldr(X4, X1, GEN_FRAME);
        self.asm.imm(X16, NONE);
        self.asm.put(a::cmp(X, X4, X16, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Ne, slow);
        self.asm.mem(IntMem::Ldrb, X4, X1, HDR_GC);
        self.asm.tbz(true, X4, GC_WATCH.trailing_zeros(), slow);
        if plan.needs_registration {
            self.asm.mem(IntMem::LdrW, X4, X1, GEN_FLAGS);
            let registered = vm::generator::FINALIZER_REGISTERED.trailing_zeros();
            self.asm.tbz(false, X4, registered, slow);
        }
        for slot in 0..plan.live {
            self.asm.ldr(X4, BASE, slot as i64 * 8);
            self.asm.str(X4, X1, GEN_IMAGE + slot as i64 * 8);
        }
        for (field, value) in [
            (GEN_IMAGE_TOP, plan.live),
            (GEN_PC, plan.resume),
            (GEN_YIELD_PC, pc),
            (GEN_SEND_SLOT, ins.b()),
        ] {
            self.asm.imm(X4, value as u64);
            self.asm.mem(IntMem::StrW, X4, X1, field);
        }
        self.asm.imm(X4, u64::from(GEN_SUSPENDED));
        self.asm.mem(IntMem::Strb, X4, X1, GEN_STATE);
        self.asm.add_const(X4, X1, GEN_EXC);
        self.asm.ldr(X5, X4, EXC_PREVIOUS);
        self.asm.str(X5, TH, TH_EXC_TOP);
        self.asm.imm(X5, 0);
        self.asm.str(X5, X4, EXC_PREVIOUS);
        // The delivery: the value to the resumer's destination, its frame becomes BASE.
        self.asm.mem(IntMem::LdrW, X5, TH, TH_DEPTH);
        self.asm.put(a::add_imm(AddSub::Sub, W, X5, X5, 1, false));
        self.asm.mem(IntMem::StrW, X5, TH, TH_DEPTH);
        self.asm.ldr(X0, BASE, ins.a() as i64 * 8);
        self.asm.ldr(X6, BASE, RET);
        self.asm.put(a::logical_imm(Logic::And, X, X6, X6, !3));
        self.asm.ldr(X7, BASE, CALLER_BASE);
        self.asm.put(a::logical_imm(Logic::And, X, X8, X2, 0xffff));
        self.asm.put(a::ldst(
            IntMem::StrX,
            X0,
            Addr::Index(X7, X8, IndexExt::Lsl, true),
        ));
        self.asm.mov(BASE, X7);
        if plan.async_for {
            self.asm.mem(IntMem::LdrW, X4, X1, GEN_FLAGS);
            self.asm.put(a::logical_imm(Logic::And, W, X4, X4, u64::from(!vm::generator::ASYNC_RUNNING)));
            self.asm.mem(IntMem::StrW, X4, X1, GEN_FLAGS);
            // Plain async yields take SEND's jump without a consumer back-edge tick.
            self.asm.mem(IntMem::Ldrsw, X9, X6, -4);
            self.asm.put(a::add_shifted(AddSub::Add, X, X0, X6, X9, Shift::Lsl, 2));
            self.asm.b(Target::Label(self.to_transfer));
            return true;
        }
        self.asm.put(a::cmp_imm(W, X3, iterating, false));
        self.asm.b_cond(Cond::Eq, iter);
        // After a `SEND` or the call.
        self.asm.mov(X0, X6);
        self.asm.b(Target::Label(self.to_transfer));
        // The loop body (the `ITER_NEXT_GEN`'s jump from the return word), then the
        // consumer's safepoint: its loop's hot counter at the body and the poll.
        self.asm.bind(iter);
        self.asm.mem(IntMem::Ldrsw, X9, X6, -4);
        self.asm
            .put(a::add_shifted(AddSub::Add, X, X0, X6, X9, Shift::Lsl, 2));
        if self.input.counters {
            self.asm.ldr(X10, BASE, FUNC);
            self.asm
                .put(a::logical_imm(Logic::And, X, X10, X10, Value::PAYLOAD_MASK));
            self.asm.ldr(X10, X10, FUNC_KBASE);
            self.asm.mem(IntMem::LdrW, X11, X10, K_HOT_MASK);
            self.asm.put(a::shift_imm(Shift::Lsr, X, X12, X0, 2));
            self.asm
                .put(a::logical_reg(Logic::And, X, X12, X12, X11, Shift::Lsl, 0));
            self.asm.ldr(X10, X10, K_HOT);
            self.asm
                .put(a::add_shifted(AddSub::Add, X, X10, X10, X12, Shift::Lsl, 1));
            self.asm.mem(IntMem::Ldrh, X11, X10, 0);
            self.asm.put(a::add_imm(AddSub::Sub, W, X12, X11, 1, false));
            self.asm.mem(IntMem::Strh, X12, X10, 0);
            self.asm.put(a::cmp_imm(W, X11, 1, false));
            self.asm.b_cond(Cond::Eq, service);
        }
        self.asm.mem(IntMem::LdrW, X12, TH, TH_POLL);
        self.asm.cbz(true, W, X12, service);
        self.asm.b(Target::Label(self.to_transfer));
        // The safepoint publishes the consumer's `ITER_NEXT_GEN` (the latch, two words before
        // the return word) and services the trip and the poll.
        let section = core::mem::replace(&mut self.asm.section, Section::Cold);
        self.asm.bind(service);
        self.asm.add_const(X2, X6, -8);
        self.asm.mov(X4, X0);
        self.asm.mov(X0, SHARED);
        self.asm.mov(X1, TH);
        self.asm.mov(X3, BASE);
        self.asm.branch(a::bl(0), Target::Far(Far::Service));
        self.asm.cbz(true, X, X0, self.to_leave);
        self.asm.ldr(X0, TH, TH_PC);
        self.asm.b(Target::Label(self.to_transfer));
        self.asm.section = section;
        true
    }

    /// `EXC_ENTER` (`R[A]` = the handled exception, which becomes `R[D]`) or, without
    /// `enter`, `EXC_LEAVE` (the handled exception becomes `R[A]`), on the thread's top
    /// handled-exception entry as `VmThread::set_top_handled`: an entry owned by a watched
    /// object (a generator) takes the generic step for its barrier.
    fn exc_handled(&mut self, pc: usize, len: usize, ins: Ins, enter: bool) -> bool {
        let (dest, source) = (ins.a(), if enter { ins.d() } else { ins.a() });
        if dest * 8 > MAX_SLOT_BYTES || source * 8 > MAX_SLOT_BYTES {
            return false;
        }
        let slow = self.slow(pc, len);
        let store = self.asm.label();
        self.asm.ldr(X1, TH, TH_EXC_TOP);
        self.asm.ldr(X2, X1, EXC_OWNER);
        self.asm.cbz(false, X, X2, store);
        self.asm.mem(IntMem::Ldrb, X3, X2, HDR_GC);
        self.asm.tbz(true, X3, GC_WATCH.trailing_zeros(), slow);
        self.asm.bind(store);
        self.asm.ldr(X4, BASE, source as i64 * 8);
        if enter {
            self.asm.ldr(X0, X1, EXC_VALUE);
        }
        self.asm.str(X4, X1, EXC_VALUE);
        if enter {
            self.asm.str(X0, BASE, dest as i64 * 8);
        }
        true
    }

    /// `MAKE_FUNCTION`: [`make_function`] of `K[B]` and the spec `K[C]` with the
    /// instruction published, as the handler.
    fn make_function(&mut self, pc: usize, len: usize, ins: Ins) -> bool {
        let slots = [ins.a(), ins.b(), ins.c()];
        if slots.iter().any(|&slot| slot * 8 > MAX_SLOT_BYTES) {
            return false;
        }
        let helper: unsafe extern "C" fn(*mut Thread, Value, Value) -> u64 = make_function;
        self.asm.ldr(X5, KBASE, ins.b() as i64 * 8);
        self.asm.ldr(X6, KBASE, ins.c() as i64 * 8);
        let args = [Arg::Reg(X5), Arg::Reg(X6)];
        self.call_published(pc, len, helper as usize, &args, Some(ins.a()), true);
        true
    }

    /// `EXC_MATCH`: [`exc_match`] with the instruction published, as the handler's
    /// `match_slow`.
    fn exception_match(&mut self, pc: usize, len: usize, ins: Ins) -> bool {
        let slots = [ins.a(), ins.b(), ins.c()];
        if slots.iter().any(|&slot| slot * 8 > MAX_SLOT_BYTES) {
            return false;
        }
        self.asm.ldr(X5, BASE, ins.b() as i64 * 8);
        self.asm.ldr(X6, BASE, ins.c() as i64 * 8);
        let helper: unsafe extern "C" fn(*mut Thread, Value, Value) -> u64 = exc_match;
        let args = [Arg::Reg(X5), Arg::Reg(X6)];
        self.call_published(pc, len, helper as usize, &args, Some(ins.a()), true);
        true
    }

    /// `ITER_NEXT_NATIVE`: [`iter_native`] with the instruction published, as the
    /// interpreter's handler (dict key and value leaves; a row straight into the loop body's
    /// `UNPACK` where [`fused_row`] allows, continuing after it; else the native next body);
    /// an iterator without a native next body counts a miss and takes the generic step.
    fn iter_next_native(&mut self, pc: usize, len: usize, ins: Ins) -> bool {
        let Some((target, _)) = self.iter_target(pc, len, ins) else {
            return false;
        };
        let source = ins.b();
        let row = fused_row(self.input, pc, len, target);
        if source * 8 > MAX_SLOT_BYTES
            || row.is_some_and(|(first, count)| (first + count) * 8 > MAX_SLOT_BYTES)
        {
            return false;
        }
        let slow = self.ic_slow(pc, len);
        let taken = self.taken(pc, target);
        let past = row.map(|_| self.taken(pc, target + 1));
        let (raise, off, general) = (self.to_raise, self.asm.label(), self.asm.label());
        // A dict iterator's leaf steps first ([`dict_leaf`]: nothing published).
        self.asm.ldr(X1, BASE, source as i64 * 8);
        self.asm.tag(X2, X1);
        self.asm.cmp_tag(X2, HEAP_HI);
        self.asm.b_cond(Cond::Ne, general);
        self.asm
            .put(a::logical_imm(Logic::And, X, X2, X1, Value::PAYLOAD_MASK));
        self.asm.mem(IntMem::Ldrb, X2, X2, HDR_KIND);
        self.asm
            .put(a::cmp_imm(W, X2, ObjKind::DictIter as u32, false));
        self.asm.b_cond(Cond::Ne, general);
        self.asm.mov(X0, TH);
        self.asm.add_const(X2, BASE, ins.a() as i64 * 8);
        match row {
            Some((first, 2)) => self.asm.add_const(X3, BASE, first as i64 * 8),
            _ => self.asm.imm(X3, 0),
        }
        let leaf: unsafe extern "C" fn(*mut Thread, Value, *mut Value, *mut Value) -> u64 =
            dict_leaf;
        self.asm.imm(X16, (leaf as usize) as u64);
        self.asm.put(a::branch_reg(BranchReg::Blr, X16));
        self.asm.put(a::cmp_imm(X, X0, ITER_ITEM as u32, false));
        self.asm.b_cond(Cond::Eq, taken);
        if let Some(past) = past {
            self.asm.put(a::cmp_imm(X, X0, ITER_ROW as u32, false));
            self.asm.b_cond(Cond::Eq, past);
        }
        self.asm.put(a::cmp_imm(X, X0, ITER_MISS as u32, false));
        self.asm.b_cond(Cond::Ne, self.pcs[pc + len]);
        self.asm.bind(general);
        self.asm.add_const(X17, KBASE, self.delta(pc));
        self.asm.put(a::ldst_pair(
            PairOp::StpX,
            X17,
            BASE,
            PairAddr::Offset(TH, TH_PC),
        ));
        self.asm.ldr(X1, BASE, source as i64 * 8);
        self.asm.add_const(X2, BASE, ins.a() as i64 * 8);
        if let Some((first, count)) = row {
            self.asm.add_const(X3, BASE, first as i64 * 8);
            self.asm.imm(X4, count as u64);
        } else {
            self.asm.imm(X3, 0);
            self.asm.imm(X4, 0);
        }
        self.asm.mov(X0, TH);
        let helper: unsafe extern "C" fn(*mut Thread, Value, *mut Value, *mut Value, usize) -> u64 =
            iter_native;
        self.asm.imm(X16, (helper as usize) as u64);
        self.asm.put(a::branch_reg(BranchReg::Blr, X16));
        self.asm.imm(X16, Value::ERR.to_bits());
        self.asm.put(a::cmp(X, X0, X16, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Eq, raise);
        self.asm.put(a::cmp_imm(X, X0, ITER_MISS as u32, false));
        self.asm.b_cond(Cond::Eq, slow);
        self.asm.mem(IntMem::Ldrb, X17, TH, ALLOWED);
        self.asm.cbz(false, W, X17, off);
        self.asm.put(a::cmp_imm(X, X0, ITER_ITEM as u32, false));
        self.asm.b_cond(Cond::Eq, taken);
        if let Some(past) = past {
            self.asm.put(a::cmp_imm(X, X0, ITER_ROW as u32, false));
            self.asm.b_cond(Cond::Eq, past);
        }
        // Exhausted: the next instruction. A step that switched the tier off continues in
        // the interpreter where the outcome leads.
        let section = core::mem::replace(&mut self.asm.section, Section::Cold);
        self.asm.bind(off);
        self.asm.mov(X1, X0);
        self.asm.add_const(X0, KBASE, self.delta(pc + len));
        self.asm
            .put(a::cmp_imm(X, X1, ITER_EXHAUSTED as u32, false));
        self.asm.b_cond(Cond::Eq, self.to_continue);
        self.asm.add_const(X0, KBASE, self.delta(target));
        self.asm.put(a::cmp_imm(X, X1, ITER_ITEM as u32, false));
        self.asm.b_cond(Cond::Eq, self.to_continue);
        self.asm.add_const(X0, KBASE, self.delta(target + 1));
        self.asm.b(Target::Label(self.to_continue));
        self.asm.section = section;
        true
    }

    /// Branches to `slow` unless the value at `[function + field]` is an exact dict whose
    /// keys version is `version`.
    fn dict_version(&mut self, function: Gpr, field: i64, version: u32, slow: Label) {
        self.asm.ldr(X2, function, field);
        self.asm.tag(X4, X2);
        self.asm.cmp_tag(X4, DICT_HI);
        self.asm.b_cond(Cond::Ne, slow);
        self.asm
            .put(a::logical_imm(Logic::And, X, X2, X2, Value::PAYLOAD_MASK));
        self.asm.mem(IntMem::LdrW, X4, X2, DICT_KEYS_VERSION);
        self.asm.imm(X16, u64::from(version));
        self.asm.put(a::cmp(W, X4, X16, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Ne, slow);
    }

    /// The typed entry (ADR 0184) of the cached native `callee` (live in `x11`), called with
    /// the `count` values from slot `first` when its definition word is still the one
    /// compiled for and each value's tag fits the sig's kind (converted exactly, as the trace
    /// recorder does); the boxed result to `R[dest]`, then `done`. Any other case continues at
    /// the code emitted after this, the generic call. `false` (nothing emitted) when the
    /// callee has no typed entry for this call.
    #[allow(clippy::too_many_arguments, reason = "the call window's parts")]
    fn typed_native(
        &mut self,
        pc: usize,
        len: usize,
        callee: Value,
        receiver_guarded: bool,
        first: usize,
        count: usize,
        dest: usize,
        done: Label,
    ) -> bool {
        let Some((def, sig)) = typed_target(callee, count, receiver_guarded) else {
            return false;
        };
        if (first + count) * 8 > MAX_SLOT_BYTES {
            return false;
        }
        let generic = self.asm.label();
        // The definition word: a library close may replace it.
        self.asm
            .put(a::logical_imm(Logic::And, X, X12, X11, Value::PAYLOAD_MASK));
        self.asm.ldr(X12, X12, NATIVE_DEF);
        self.asm.imm(X16, core::ptr::from_ref(def).addr() as u64);
        self.asm.put(a::cmp(X, X12, X16, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Ne, generic);
        let python_ints = def.typed_window.is_some_and(|window| window.python_ints);
        let (mut gprs, mut fprs) = (u8::from(sig.thread), 0_u8);
        for (index, &kind) in sig.args.iter().enumerate() {
            self.asm.ldr(X9, BASE, (first + index) as i64 * 8);
            match kind {
                SigArg::Value => {
                    self.asm.mov(reg(gprs), X9);
                    gprs += 1;
                }
                SigArg::Bool => {
                    self.asm.tag(X10, X9);
                    self.asm.cmp_tag(X10, BOOL_HI);
                    self.asm.b_cond(Cond::Ne, generic);
                    self.asm
                        .put(a::logical_imm(Logic::And, X, reg(gprs), X9, 1));
                    gprs += 1;
                }
                SigArg::F64 | SigArg::F32 => {
                    let double = freg(fprs);
                    fprs += 1;
                    self.asm.tag(X10, X9);
                    self.asm.load_double(X9, X10, double, generic);
                    if kind == SigArg::F32 {
                        self.asm.put(Ok(a::fcvt_s_from_d(double, double)));
                    }
                }
                _ => {
                    let (low, high) = int_range(kind).unwrap_or((i64::MIN, i64::MAX));
                    self.asm.tag(X10, X9);
                    self.asm.cmp_tag(X10, INT_HI);
                    if python_ints {
                        self.asm.b_cond(Cond::Ne, generic);
                        self.asm.sext(X12, X9);
                    } else {
                        let (int, have) = (self.asm.label(), self.asm.label());
                        self.asm.b_cond(Cond::Eq, int);
                        self.asm.b_cond(Cond::Hi, generic);
                        // Accept a float that round-trips exactly, excluding NaN and
                        // saturation at i64::MAX.
                        self.asm.put(a::fmov_from_gpr(D16, X9));
                        self.asm.put(a::fp_to_int(FpInt::Fcvtzs, X, X12, D16));
                        self.asm.put(a::int_to_fp(true, X, D17, X12, 0));
                        self.asm.put(Ok(a::fcmp(false, D16, Some(D17))));
                        self.asm.b_cond(Cond::Ne, generic);
                        self.asm.imm(X16, i64::MAX as u64);
                        self.asm.put(a::cmp(X, X12, X16, Shift::Lsl, 0));
                        self.asm.b_cond(Cond::Eq, generic);
                        self.asm.b(Target::Label(have));
                        self.asm.bind(int);
                        self.asm.sext(X12, X9);
                        self.asm.bind(have);
                    }
                    if low != i64::MIN {
                        self.asm.imm(X16, low as u64);
                        self.asm.put(a::cmp(X, X12, X16, Shift::Lsl, 0));
                        self.asm.b_cond(Cond::Lt, generic);
                    }
                    if high != i64::MAX {
                        self.asm.imm(X16, high as u64);
                        self.asm.put(a::cmp(X, X12, X16, Shift::Lsl, 0));
                        self.asm.b_cond(Cond::Gt, generic);
                    }
                    self.asm.mov(reg(gprs), X12);
                    gprs += 1;
                }
            }
        }
        if sig.thread {
            self.asm.mov(X0, TH);
        }
        let quiet = crate::helpers::typed::quiet(sig);
        if !quiet {
            self.asm.add_const(X17, KBASE, self.delta(pc));
            self.asm.put(a::ldst_pair(
                PairOp::StpX,
                X17,
                BASE,
                PairAddr::Offset(TH, TH_PC),
            ));
        }
        self.asm.imm(X16, sig.entry.addr() as u64);
        self.asm.put(a::branch_reg(BranchReg::Blr, X16));
        let (raise, off) = (self.to_raise, self.asm.label());
        if sig.throws() {
            self.asm.imm(X16, Value::ERR.to_bits());
            self.asm.put(a::cmp(X, X0, X16, Shift::Lsl, 0));
            self.asm.b_cond(Cond::Eq, raise);
        }
        if sig.effects.contains(SigEffects::CALLBACKS) {
            // A callback's exception stays pending while the entry returns.
            self.asm.ldr(X9, TH, TH_EXC);
            self.asm.imm(X16, NONE);
            self.asm.put(a::cmp(X, X9, X16, Shift::Lsl, 0));
            self.asm.b_cond(Cond::Ne, raise);
        }
        self.box_c_result(sig.ret);
        self.asm.str(X0, BASE, dest as i64 * 8);
        if !quiet {
            self.asm.mem(IntMem::Ldrb, X17, TH, ALLOWED);
            self.asm.cbz(false, W, X17, off);
        }
        self.asm.b(Target::Label(done));
        let section = core::mem::replace(&mut self.asm.section, Section::Cold);
        self.asm.bind(off);
        self.asm.add_const(X0, KBASE, self.delta(pc + len));
        self.asm.b(Target::Label(self.to_continue));
        self.asm.section = section;
        self.asm.bind(generic);
        true
    }

    /// The leaf body (`MethodDef::as_leaf`, ADR 0223) of the cached native `callee` (live in
    /// `x11`), called through [`leaf_window`] with the `count` values from slot `first` when
    /// its definition word is still the one compiled for; the helper checks the receiver and
    /// the declared argument kinds and declines before running anything. The result to
    /// `R[dest]`, then `done`. A decline continues at the code emitted after this, the generic
    /// call, with the callee (`R[window - 2]`) back in `x11`. `false` (nothing emitted) when
    /// the callee declares no leaf for this call.
    #[allow(clippy::too_many_arguments, reason = "the call window's parts")]
    fn leaf_native(
        &mut self,
        pc: usize,
        len: usize,
        callee: Value,
        window: usize,
        first: usize,
        count: usize,
        dest: usize,
        done: Label,
    ) -> bool {
        let Some(def) = leaf_target(callee, count) else {
            return false;
        };
        if (first + count) * 8 > MAX_SLOT_BYTES {
            return false;
        }
        let (generic, decline) = (self.asm.label(), self.asm.label());
        // The definition word: a library close may replace it.
        self.asm
            .put(a::logical_imm(Logic::And, X, X12, X11, Value::PAYLOAD_MASK));
        self.asm.ldr(X12, X12, NATIVE_DEF);
        self.asm.imm(X16, core::ptr::from_ref(def).addr() as u64);
        self.asm.put(a::cmp(X, X12, X16, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Ne, generic);
        let quiet = leaf_quiet(def);
        if !quiet {
            self.asm.add_const(X17, KBASE, self.delta(pc));
            self.asm.put(a::ldst_pair(
                PairOp::StpX,
                X17,
                BASE,
                PairAddr::Offset(TH, TH_PC),
            ));
        }
        self.asm.mov(X0, TH);
        self.asm.mov(X1, X11);
        self.asm.add_const(X2, BASE, first as i64 * 8);
        self.asm.imm(X3, count as u64);
        let helper: unsafe extern "C" fn(*mut Thread, Value, *const Value, usize) -> u64 = leaf_window;
        self.call_leaf(helper as *const ());
        self.asm.imm(X16, UNBOUND);
        self.asm.put(a::cmp(X, X0, X16, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Eq, decline);
        let (raise, off) = (self.to_raise, self.asm.label());
        if def.leaf.is_some_and(|leaf| leaf.effects.contains(SigEffects::THROWS)) {
            self.asm.imm(X16, Value::ERR.to_bits());
            self.asm.put(a::cmp(X, X0, X16, Shift::Lsl, 0));
            self.asm.b_cond(Cond::Eq, raise);
        }
        self.asm.str(X0, BASE, dest as i64 * 8);
        if !quiet {
            self.asm.mem(IntMem::Ldrb, X17, TH, ALLOWED);
            self.asm.cbz(false, W, X17, off);
        }
        self.asm.b(Target::Label(done));
        let section = core::mem::replace(&mut self.asm.section, Section::Cold);
        self.asm.bind(off);
        self.asm.add_const(X0, KBASE, self.delta(pc + len));
        self.asm.b(Target::Label(self.to_continue));
        self.asm.section = section;
        self.asm.bind(decline);
        // The call clobbered the callee register the generic call reads.
        self.asm.ldr(X11, BASE, (window as i64 - 2) * 8);
        self.asm.bind(generic);
        true
    }

    /// The `Value` of a typed entry's C result `ret` (in `x0`/`d0`) into `x0`, boxed as
    /// jit-ir.md §6.3 says (`Void` is `undefined` in JS code, `None` elsewhere).
    fn box_c_result(&mut self, ret: SigRet) {
        let int = |signed: bool, bits: u32| {
            let op = if signed {
                BitfieldAlias::Sbfx
            } else {
                BitfieldAlias::Ubfx
            };
            a::bitfield_alias(op, X, X0, X0, 0, bits)
        };
        match ret {
            SigRet::Value => {}
            SigRet::Void => {
                let js = self.input.code.has_flags(compiler::CodeFlags::JS);
                self.asm.imm(X0, if js { UNDEFINED } else { NONE });
            }
            SigRet::Bool => {
                self.asm.put(a::logical_imm(Logic::And, X, X0, X0, 1));
                self.asm.imm(X16, FALSE);
                self.asm.put(a::logical_reg(Logic::Orr, X, X0, X0, X16, Shift::Lsl, 0));
            }
            SigRet::I8 | SigRet::I16 | SigRet::I32 | SigRet::U8 | SigRet::U16 | SigRet::U32 => {
                let (signed, bits) = match ret {
                    SigRet::I8 => (true, 8),
                    SigRet::I16 => (true, 16),
                    SigRet::I32 => (true, 32),
                    SigRet::U8 => (false, 8),
                    SigRet::U16 => (false, 16),
                    _ => (false, 32),
                };
                self.asm.put(int(signed, bits));
                self.asm.box_native_int(X0);
            }
            SigRet::I64 | SigRet::U64 | SigRet::Ptr => {
                // The immediate when in range, else the nearest float.
                let signed = ret == SigRet::I64;
                self.asm.put(a::int_to_fp(signed, X, D0, X0, 0));
                if signed {
                    self.asm.sext(X17, X0);
                    self.asm.put(a::cmp(X, X17, X0, Shift::Lsl, 0));
                } else {
                    self.asm.put(a::tst_imm(X, X0, !((1 << 46) - 1)));
                }
                self.asm.put(a::fmov_to_gpr(X17, D0));
                self.asm.box_native_int(X0);
                self.asm.put(a::cond_select(CondSel::Csel, X, X0, X0, X17, Cond::Eq));
            }
            SigRet::F32 | SigRet::F64 => {
                if ret == SigRet::F32 {
                    self.asm.put(Ok(a::fcvt_d_from_s(D0, D0)));
                }
                self.asm.box_double(X0, D0);
            }
        }
    }

    fn job_yield<const CALL: bool>(&mut self, slot: usize, (at, live, ins): (u32, u32, Ins), slow: Label) {
        self.asm.mov(X0, TH);
        self.asm.mov(X1, BASE);
        self.asm.ldr(X2, BASE, slot as i64 * 8);
        self.asm.imm(X3, u64::from(at));
        self.asm.imm(X4, u64::from(live));
        self.asm.imm(X5, u64::from(ins.bits()));
        self.call_leaf(vm::generator::try_job_yield::<CALL> as *const ());
        self.asm.cbz(false, X, X0, slow);
        self.asm.b(Target::Label(self.to_transfer));
    }

    /// `CALL_METHOD_NATIVE`: under the site's live guards (callee identity, window word, and
    /// the receiver's exact type version, or an empty `NoSelf` receiver slot for a module
    /// function) the cached native body is called directly as the interpreter's fast path
    /// does, with the instruction published; a raise leaves with `EXIT_RAISE` at it, and when
    /// the call switched the tier off the interpreter continues after it. `list.append` on an
    /// exact list appends ([`Self::append`]).
    fn call_native_method(&mut self, pc: usize, len: usize, ins: Ins) -> bool {
        let (dest, window, count) = (ins.a(), ins.b(), ins.c());
        if len != 2
            || window < 2
            || (window + count) * 8 > MAX_SLOT_BYTES
            || dest * 8 > MAX_SLOT_BYTES
        {
            return false;
        }
        let index = self.input.canon[pc + 1].bits() as usize;
        let Some(site) = self.input.code.call_sites().get(index) else {
            return false;
        };
        let (aux, cached) = (site.aux, site.cached);
        let compiled = vm::jit_api::compiled_method_leaf(site).filter(|leaf| leaf.arity() == count);
        let append = aux & vm::jit_api::AUX_LIST_APPEND != 0;
        if append && count != 1 { return false; }
        let projected = if aux & vm::jit_api::AUX_ASYNC_NEXT != 0 {
            let Some(plan) = next_call_yield(self.input.code, pc + len, ins, cached) else { return false };
            Some(plan)
        } else { None };
        let site = core::ptr::from_ref(site).addr() as u64;
        let slow = self.slow(pc, len);
        self.exec_guard(pc, slow);
        self.asm.imm(X9, site);
        self.asm.ldr(X10, X9, SITE_CACHED);
        self.asm.ldr(X11, BASE, (window as i64 - 2) * 8);
        self.asm.put(a::cmp(X, X10, X11, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Ne, slow);
        self.asm.mem(IntMem::LdrW, X12, X9, SITE_AUX);
        if aux < 1 << 12 {
            self.asm.put(a::cmp_imm(W, X12, aux, false));
        } else {
            self.asm.imm(X16, u64::from(aux));
            self.asm.put(a::cmp(W, X12, X16, Shift::Lsl, 0));
        }
        self.asm.b_cond(Cond::Ne, slow);
        if append {
            self.asm.ldr(X0, BASE, window as i64 * 8);
            self.asm.ldr(X7, BASE, (window as i64 + 1) * 8);
            self.append(pc, len, slow, Some(dest));
            self.asm.imm(X0, NONE);
            self.asm.str(X0, BASE, dest as i64 * 8);
            return true;
        }
        let no_self = aux == vm::jit_api::AUX_NO_SELF;
        if no_self {
            self.asm.ldr(X12, BASE, window as i64 * 8);
            self.asm.imm(X16, NO_SELF);
            self.asm.put(a::cmp(X, X12, X16, Shift::Lsl, 0));
            self.asm.b_cond(Cond::Ne, slow);
            self.asm.mem(IntMem::LdrW, X12, X9, SITE_VERSION);
            const _: () = assert!(vm::quicken::POISON == u32::MAX, "`cmn #1` tests for it");
            self.asm.put(a::cmn_imm(W, X12, 1, false));
            self.asm.b_cond(Cond::Eq, slow);
        } else {
            if !self.heap_version(window, slow, true) {
                return false;
            }
            self.asm.mem(IntMem::LdrW, X12, X9, SITE_VERSION);
            self.asm.put(a::cmp(W, X4, X12, Shift::Lsl, 0));
            self.asm.b_cond(Cond::Ne, slow);
        }
        if !no_self && let Some((leaf, def)) = array_target(cached) {
            // The site can be retrained after compilation. Guard the live definition
            // too: guarding only site.cached == callee does not pin a compiled target.
            self.asm.imm(X16, cached.to_bits());
            self.asm.put(a::cmp(X, X11, X16, Shift::Lsl, 0));
            self.asm.b_cond(Cond::Ne, slow);
            self.asm.put(a::logical_imm(Logic::And, X, X12, X11, Value::PAYLOAD_MASK));
            self.asm.ldr(X12, X12, NATIVE_DEF);
            self.asm.imm(X16, core::ptr::from_ref(def).addr() as u64);
            self.asm.put(a::cmp(X, X12, X16, Shift::Lsl, 0));
            self.asm.b_cond(Cond::Ne, slow);
            self.asm.mov(X0, TH);
            self.asm.imm(X1, leaf as u64);
            self.asm.add_const(X2, BASE, window as i64 * 8);
            self.asm.imm(X3, count as u64);
            self.call_leaf(array_window as *const ());
            self.asm.imm(X16, UNBOUND);
            self.asm.put(a::cmp(X, X0, X16, Shift::Lsl, 0));
            self.asm.b_cond(Cond::Eq, slow);
            self.asm.str(X0, BASE, dest as i64 * 8);
            return true;
        }
        if let Some(plan) = projected {
            self.job_yield::<true>(window, plan, slow);
            return true;
        }
        let done = self.asm.label();
        if self.input.exec.get(pc) == Some(&(Op::CALL_METHOD_LEAF as u8)) {
            // A call-free leaf (an array push or pop, a Map or Set operation, a `Math`
            // function): it answers in place, publishing nothing; a decline calls the native
            // body as below. The common ones are machine code here ([`Self::method_leaf`]),
            // which declines to the Rust leaf.
            let decline = self.asm.label();
            if let Some(leaf) = compiled {
                let rust = self.asm.label();
                self.method_leaf(leaf, window, dest, rust, done);
                self.asm.bind(rust);
            }
            self.asm.mov(X0, TH);
            self.asm.imm(X1, site);
            self.asm.add_const(X2, BASE, window as i64 * 8);
            self.asm.imm(X3, count as u64);
            let leaf: unsafe extern "C" fn(*mut Thread, *const CallCache, *const Value, usize) -> u64 =
                vm::jit_api::method_leaf_site;
            self.call_leaf(leaf as *const ());
            self.asm.imm(X16, UNBOUND);
            self.asm.put(a::cmp(X, X0, X16, Shift::Lsl, 0));
            self.asm.b_cond(Cond::Eq, decline);
            self.asm.str(X0, BASE, dest as i64 * 8);
            self.asm.b(Target::Label(done));
            self.asm.bind(decline);
            // The call clobbered the callee register the typed entry reads.
            self.asm.ldr(X11, BASE, (window as i64 - 2) * 8);
        }
        let (first, nargs) = if no_self {
            (window + 1, count)
        } else {
            (window, count + 1)
        };
        self.typed_native(pc, len, cached, !no_self, first, nargs, dest, done);
        self.leaf_native(pc, len, cached, window, first, nargs, dest, done);
        self.asm.add_const(X17, KBASE, self.delta(pc));
        self.asm.put(a::ldst_pair(
            PairOp::StpX,
            X17,
            BASE,
            PairAddr::Offset(TH, TH_PC),
        ));
        self.asm.mov(X0, TH);
        self.asm.imm(X1, site);
        // A `NoSelf` window's arguments start after the empty receiver slot.
        if no_self {
            self.asm.add_const(X2, BASE, (window as i64 + 1) * 8);
            self.asm.imm(X3, count as u64);
        } else {
            self.asm.add_const(X2, BASE, window as i64 * 8);
            self.asm.imm(X3, (count + 1) as u64);
        }
        let native: unsafe extern "C" fn(*mut Thread, *const CallCache, *const Value, usize) -> u64 =
            vm::jit_api::native_method_site;
        self.asm.imm(X16, (native as usize) as u64);
        self.asm.put(a::branch_reg(BranchReg::Blr, X16));
        let raise = self.to_raise;
        self.asm.imm(X16, Value::ERR.to_bits());
        self.asm.put(a::cmp(X, X0, X16, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Eq, raise);
        self.asm.str(X0, BASE, dest as i64 * 8);
        let off = self.asm.label();
        self.asm.mem(IntMem::Ldrb, X17, TH, ALLOWED);
        self.asm.cbz(false, W, X17, off);
        self.asm.bind(done);
        let section = core::mem::replace(&mut self.asm.section, Section::Cold);
        self.asm.bind(off);
        self.asm.add_const(X0, KBASE, self.delta(pc + len));
        self.asm.b(Target::Label(self.to_continue));
        self.asm.section = section;
        true
    }

    /// The `CALL_METHOD_LEAF` leaf `leaf` as machine code, after [`Self::call_native_method`]'s
    /// guards (site in `x9`; for a receiver leaf, the receiver in `x0`, its tag in `x1` and
    /// address in `x2`): the answer to `R[dest]`, then `done`. Whatever the Rust leaf
    /// (`MethodLeaf::run_leaf`, `MathLeaf::run`) would decline, and the cases it answers that
    /// this code leaves to it, go to `rust`, with nothing changed.
    fn method_leaf(&mut self, leaf: CompiledLeaf, window: usize, dest: usize, rust: Label, done: Label) {
        let (arg, dest) = ((window as i64 + 1) * 8, dest as i64 * 8);
        if let Some(id) = leaf.math_id() {
            self.asm.mem(IntMem::Ldrb, X12, X9, SITE_MATH_LEAF);
            self.asm.put(a::cmp_imm(W, X12, u32::from(id), false));
            self.asm.b_cond(Cond::Ne, rust);
            self.asm.ldr(X0, BASE, arg);
            self.asm.tag(X1, X0);
        }
        let section = self.asm.section;
        match leaf {
            CompiledLeaf::ArrayPush => {
                // `JS_LOCKED`, growth, a length past 2^32 - 2 and a store that needs the
                // barrier decline; a sorting list too (its writes mark it modified).
                self.asm.cmp_tag(X1, LIST_HI);
                self.asm.b_cond(Cond::Ne, rust);
                self.asm.mem(IntMem::LdrW, X5, X2, HDR_AUX);
                self.asm.tbz(true, X5, LIST_JS_LOCKED.trailing_zeros(), rust);
                self.asm.mem(IntMem::Ldrb, X5, X2, LIST_SORTING);
                self.asm.cbz(true, W, X5, rust);
                self.asm.ldr(X4, X2, LIST_LEN);
                self.asm.ldr(X5, X2, LIST_CAP);
                self.asm.put(a::cmp(X, X4, X5, Shift::Lsl, 0));
                self.asm.b_cond(Cond::Hs, rust);
                self.asm.put(a::add_imm(AddSub::Add, X, X6, X4, 1, false));
                self.asm.put(a::shift_imm(Shift::Lsr, X, X5, X6, 32));
                self.asm.cbz(true, X, X5, rust);
                self.asm.ldr(X7, BASE, arg);
                self.asm.guard_indexed_store(X2, X7, X4, rust);
                self.asm.ldr(X8, X2, LIST_ITEMS);
                self.asm.put(a::ldst(IntMem::StrX, X7, Addr::Index(X8, X4, IndexExt::Lsl, true)));
                self.asm.str(X6, X2, LIST_LEN);
                self.asm.box_native_int(X6);
            }
            CompiledLeaf::ArrayPop => {
                let empty = self.asm.label();
                self.asm.cmp_tag(X1, LIST_HI);
                self.asm.b_cond(Cond::Ne, rust);
                self.asm.mem(IntMem::LdrW, X5, X2, HDR_AUX);
                self.asm.tbz(true, X5, LIST_JS_LOCKED.trailing_zeros(), rust);
                self.asm.tbz(true, X5, LIST_JS_HOLES.trailing_zeros(), rust);
                self.asm.mem(IntMem::Ldrb, X5, X2, LIST_SORTING);
                self.asm.cbz(true, W, X5, rust);
                self.asm.ldr(X4, X2, LIST_LEN);
                self.asm.cbz(false, X, X4, empty);
                self.asm.put(a::add_imm(AddSub::Sub, X, X4, X4, 1, false));
                self.asm.ldr(X8, X2, LIST_ITEMS);
                self.asm.put(a::ldst(IntMem::LdrX, X6, Addr::Index(X8, X4, IndexExt::Lsl, true)));
                self.asm.str(X4, X2, LIST_LEN);
                self.asm.section = Section::Cold;
                self.asm.bind(empty);
                self.asm.imm(X6, UNDEFINED);
                self.asm.str(X6, BASE, dest);
                self.asm.b(Target::Label(done));
                self.asm.section = section;
            }
            CompiledLeaf::StringCharCodeAt => {
                // Inline one-byte text and an immediate int index; out of range is NaN.
                let nan = self.asm.label();
                self.asm.cmp_tag(X1, STR_HI);
                self.asm.b_cond(Cond::Ne, rust);
                self.asm.ldr(X7, BASE, arg);
                self.asm.tag(X5, X7);
                self.asm.cmp_tag(X5, INT_HI);
                self.asm.b_cond(Cond::Ne, rust);
                self.asm.mem(IntMem::LdrW, X5, X2, STR_STATE);
                self.asm.put(a::tst_imm(W, X5, u64::from(STR_WIDE)));
                self.asm.b_cond(Cond::Ne, rust);
                self.asm.tbz(true, X5, Str::PREFIX_FLAG.trailing_zeros(), rust);
                self.asm.sext(X6, X7);
                self.asm.ldr(X4, X2, STR_LENGTH);
                self.asm.put(a::cmp(X, X6, X4, Shift::Lsl, 0));
                self.asm.b_cond(Cond::Hs, nan);
                self.asm.add_const(X8, X2, STR_DATA);
                self.asm.put(a::ldst(IntMem::Ldrb, X6, Addr::Index(X8, X6, IndexExt::Lsl, false)));
                self.asm.box_native_int(X6);
                self.asm.section = Section::Cold;
                self.asm.bind(nan);
                self.asm.imm(X6, NAN);
                self.asm.str(X6, BASE, dest);
                self.asm.b(Target::Label(done));
                self.asm.section = section;
            }
            CompiledLeaf::Floor | CompiledLeaf::Ceil | CompiledLeaf::Trunc | CompiledLeaf::Round => {
                // An int is its own answer; a float rounds, then boxes as `integral_value`
                // does: an int below 2^46 in magnitude unless -0, else the double.
                let (int, float, zero, boxed) =
                    (self.asm.label(), self.asm.label(), self.asm.label(), self.asm.label());
                self.asm.cmp_tag(X1, INT_HI);
                self.asm.b_cond(Cond::Eq, int);
                self.asm.b_cond(Cond::Hi, rust);
                self.asm.put(a::fmov_from_gpr(D0, X0));
                if leaf == CompiledLeaf::Round {
                    // `x` when integral (an infinity too), else `floor(x)`, plus one when the
                    // (exact) fraction is at least 0.5, with `x`'s sign or-ed in: that turns
                    // the +0 of an `x` in [-0.5, 0) into -0 and leaves every other answer
                    // (negative or NaN when `x` is) as it was.
                    self.asm.put(Ok(a::fp1(a::Fp1::Frintm, D1, D0)));
                    self.asm.put(Ok(a::fp2(a::Fp2::Fsub, D2, D0, D1)));
                    self.asm.put(a::fmov_imm(D16, 0.5_f64.to_bits()));
                    self.asm.put(Ok(a::fcmp(false, D2, Some(D16))));
                    self.asm.put(a::fmov_imm(D16, 1.0_f64.to_bits()));
                    self.asm.put(Ok(a::fp2(a::Fp2::Fadd, D2, D1, D16)));
                    self.asm.put(Ok(a::fcsel(D1, D2, D1, Cond::Ge)));
                    self.asm.put(a::fmov_to_gpr(X6, D1));
                    self.asm.put(a::shift_imm(Shift::Lsr, X, X7, X0, 63));
                    self.asm.put(a::logical_reg(Logic::Orr, X, X6, X6, X7, Shift::Lsl, 63));
                    self.asm.put(a::fmov_from_gpr(D1, X6));
                    self.asm.put(Ok(a::fp1(a::Fp1::Frintz, D2, D0)));
                    self.asm.put(Ok(a::fcmp(false, D2, Some(D0))));
                    self.asm.put(Ok(a::fcsel(D0, D0, D1, Cond::Eq)));
                } else {
                    let op = match leaf {
                        CompiledLeaf::Floor => a::Fp1::Frintm,
                        CompiledLeaf::Ceil => a::Fp1::Frintp,
                        _ => a::Fp1::Frintz,
                    };
                    self.asm.put(Ok(a::fp1(op, D0, D0)));
                }
                // NaN converts to 0 and an infinity saturates; |i| < 2^46 (`cneg` keeps
                // i64::MIN negative) is exact.
                self.asm.put(a::fp_to_int(FpInt::Fcvtzs, X, X6, D0));
                self.asm.cbz(false, X, X6, zero);
                self.asm.put(a::cmp_imm(X, X6, 0, false));
                self.asm.put(a::cond_select(CondSel::Csneg, X, X7, X6, X6, Cond::Ge));
                self.asm.put(a::tst_imm(X, X7, !((1_u64 << 46) - 1)));
                self.asm.b_cond(Cond::Ne, float);
                self.asm.bind(boxed);
                self.asm.box_native_int(X6);
                self.asm.str(X6, BASE, dest);
                self.asm.b(Target::Label(done));
                self.asm.bind(int);
                self.asm.str(X0, BASE, dest);
                self.asm.b(Target::Label(done));
                self.asm.section = Section::Cold;
                // A zero is the int 0 only as +0; -0 and NaN stay doubles.
                self.asm.bind(zero);
                self.asm.put(a::fmov_to_gpr(X6, D0));
                self.asm.cbz(false, X, X6, boxed);
                self.asm.str(X6, BASE, dest);
                self.asm.b(Target::Label(done));
                self.asm.bind(float);
                self.asm.put(a::fmov_to_gpr(X6, D0));
                self.asm.str(X6, BASE, dest);
                self.asm.b(Target::Label(done));
                self.asm.section = section;
                return;
            }
            CompiledLeaf::Sign => {
                // Both zeros and NaNs keep their bits; other Numbers select a signed unit.
                let (double, sign, preserve, store) =
                    (self.asm.label(), self.asm.label(), self.asm.label(), self.asm.label());
                self.asm.cmp_tag(X1, INT_HI);
                self.asm.b_cond(Cond::Ne, double);
                self.asm.sext(X7, X0);
                self.asm.cbz(false, X, X7, preserve);
                self.asm.b(Target::Label(sign));
                self.asm.bind(double);
                self.asm.b_cond(Cond::Hi, rust);
                self.asm.put(a::logical_imm(Logic::And, X, X8, X0, !(1_u64 << 63)));
                self.asm.cbz(false, X, X8, preserve);
                self.asm.imm(X7, f64::INFINITY.to_bits());
                self.asm.put(a::cmp(X, X8, X7, Shift::Lsl, 0));
                self.asm.b_cond(Cond::Hi, preserve);
                self.asm.mov(X7, X0);
                self.asm.bind(sign);
                self.asm.imm(X6, Value::int(1).unwrap().to_bits());
                self.asm.imm(X8, Value::int(-1).unwrap().to_bits());
                self.asm.put(a::cmp_imm(X, X7, 0, false));
                self.asm.put(a::cond_select(CondSel::Csel, X, X6, X8, X6, Cond::Lt));
                self.asm.b(Target::Label(store));
                self.asm.bind(preserve);
                self.asm.mov(X6, X0);
                self.asm.bind(store);
            }
            CompiledLeaf::Abs => {
                // An int's magnitude (2^46 does not fit: the Rust leaf boxes it); a double
                // with its sign bit cleared (NaN becomes the positive canonical NaN).
                let double = self.asm.label();
                self.asm.cmp_tag(X1, INT_HI);
                self.asm.b_cond(Cond::Ne, double);
                self.asm.sext(X6, X0);
                self.asm.put(a::cmp_imm(X, X6, 0, false));
                self.asm.put(a::cond_select(CondSel::Csneg, X, X6, X6, X6, Cond::Ge));
                self.asm.tbz(true, X6, 46, rust);
                self.asm.box_native_int(X6);
                self.asm.str(X6, BASE, dest);
                self.asm.b(Target::Label(done));
                self.asm.bind(double);
                self.asm.b_cond(Cond::Hi, rust);
                self.asm.put(a::logical_imm(Logic::And, X, X6, X0, !(1_u64 << 63)));
            }
            CompiledLeaf::Sqrt => {
                self.asm.load_double(X0, X1, D0, rust);
                self.asm.put(Ok(a::fp1(a::Fp1::Fsqrt, D0, D0)));
                self.asm.put(a::fmov_to_gpr(X6, D0));
            }
            CompiledLeaf::Min | CompiledLeaf::Max => {
                // Two ints: the lesser or greater one. Else two numbers as doubles: NaN if
                // either is (the positive canonical one), else `fmin`/`fmax` (-0 < +0).
                let max = leaf == CompiledLeaf::Max;
                let (mixed, nan) = (self.asm.label(), self.asm.label());
                self.asm.ldr(X3, BASE, arg + 8);
                self.asm.tag(X4, X3);
                self.asm.cmp_tag(X1, INT_HI);
                self.asm.and_cmp_tag(X4, INT_HI);
                self.asm.b_cond(Cond::Ne, mixed);
                self.asm.sext(X5, X0);
                self.asm.sext(X6, X3);
                self.asm.put(a::cmp(X, X5, X6, Shift::Lsl, 0));
                let pick = if max { Cond::Gt } else { Cond::Lt };
                self.asm.put(a::cond_select(CondSel::Csel, X, X6, X0, X3, pick));
                self.asm.str(X6, BASE, dest);
                self.asm.b(Target::Label(done));
                self.asm.bind(mixed);
                self.asm.load_double(X0, X1, D0, rust);
                self.asm.load_double(X3, X4, D1, rust);
                self.asm.put(Ok(a::fcmp(false, D0, Some(D1))));
                self.asm.b_cond(Cond::Vs, nan);
                let op = if max { a::Fp2::Fmax } else { a::Fp2::Fmin };
                self.asm.put(Ok(a::fp2(op, D0, D0, D1)));
                self.asm.put(a::fmov_to_gpr(X6, D0));
                self.asm.section = Section::Cold;
                self.asm.bind(nan);
                self.asm.imm(X6, NAN);
                self.asm.str(X6, BASE, dest);
                self.asm.b(Target::Label(done));
                self.asm.section = section;
            }
        }
        self.asm.str(X6, BASE, dest);
        self.asm.b(Target::Label(done));
    }

    /// Branches to `slow` unless the execution copy still holds the opcode byte the code at
    /// `pc` was compiled from: a site requickened to another plan may reuse its record's
    /// fields with another meaning (a Python plan's `aux` 0 reads as `NATIVE_FUNCTION`). A
    /// site that is also a re-entry point carries an anchor byte: the byte the anchor saved
    /// decides ([`anchored_byte`], out of line).
    fn exec_guard(&mut self, pc: usize, slow: Label) {
        let Some(&byte) = self.input.exec.get(pc) else {
            return;
        };
        let (ok, anchored) = (self.asm.label(), self.asm.label());
        self.asm.add_const(X1, KBASE, self.delta(pc));
        self.asm.mem(IntMem::Ldrb, X17, X1, 0);
        self.asm.put(a::cmp_imm(W, X17, u32::from(byte), false));
        self.asm.b_cond(Cond::Ne, anchored);
        self.asm.bind(ok);
        let section = core::mem::replace(&mut self.asm.section, Section::Cold);
        self.asm.bind(anchored);
        let jloop = u32::from(vm::jit_api::JLOOP);
        self.asm
            .put(a::add_imm(AddSub::Sub, W, X17, X17, jloop, false));
        let span = u32::from(vm::jit_api::JBASE - vm::jit_api::JLOOP);
        self.asm.put(a::cmp_imm(W, X17, span, false));
        self.asm.b_cond(Cond::Hi, slow);
        self.asm.mov(X0, TH);
        let helper: unsafe extern "C" fn(*mut Thread, *const Ins) -> u64 = anchored_byte;
        self.asm.imm(X16, (helper as usize) as u64);
        self.asm.put(a::branch_reg(BranchReg::Blr, X16));
        self.asm.put(a::cmp_imm(X, X0, u32::from(byte), false));
        self.asm.b_cond(Cond::Ne, slow);
        self.asm.b(Target::Label(ok));
        self.asm.section = section;
    }

    /// `CALL_NATIVE` of a cached builtin function (the `NATIVE_FUNCTION`, `len` and `ord`
    /// plans) under the site's live guards (callee identity, plan, an unpoisoned site): `len`
    /// of an exact str, list or tuple and `ord` of a one-character, one-byte-wide exact str
    /// inline (the interpreter's leaf hits), else `native_cached` called directly with the
    /// instruction published. Exact Python and JS class plans use [`Self::call_class`].
    fn call_native(&mut self, pc: usize, len: usize, ins: Ins) -> bool {
        let (dest, window, count) = (ins.a(), ins.b(), ins.c());
        if len != 2
            || window < 2
            || (window + count) * 8 > MAX_SLOT_BYTES
            || dest * 8 > MAX_SLOT_BYTES
        {
            return false;
        }
        let index = self.input.canon[pc + 1].bits() as usize;
        let Some(site) = self.input.code.call_sites().get(index) else {
            return false;
        };
        let (aux, cached) = (site.aux, site.cached);
        if matches!(aux, vm::jit_api::CLASS_PY_INIT | vm::jit_api::NATIVE_JS_NEW_CLASS) {
            return self.call_class(pc, len, ins, site);
        }
        let (length, ordinal) = (vm::jit_api::NATIVE_LEN, vm::jit_api::NATIVE_ORD);
        let isinstance = aux == vm::jit_api::NATIVE_ISINSTANCE;
        let js_control = aux == vm::jit_api::NATIVE_JS_CONTROL;
        if aux != vm::jit_api::NATIVE_FUNCTION
            && aux != length
            && aux != ordinal
            && !isinstance
            && !js_control
            && aux != vm::jit_api::NATIVE_JS_UNWRAP
            && aux != vm::jit_api::NATIVE_JS_CONSTRUCTOR_RESULT
            && aux != vm::jit_api::NATIVE_JS_PRIVATE
        {
            return false;
        }
        let site = core::ptr::from_ref(site).addr() as u64;
        let slow = self.slow(pc, len);
        self.exec_guard(pc, slow);
        self.asm.imm(X9, site);
        self.asm.ldr(X10, X9, SITE_CACHED);
        self.asm.ldr(X11, BASE, (window as i64 - 2) * 8);
        self.asm.put(a::cmp(X, X10, X11, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Ne, slow);
        self.asm.mem(IntMem::LdrW, X12, X9, SITE_AUX);
        if aux < 4096 {
            self.asm.put(a::cmp_imm(W, X12, aux, false));
        } else {
            self.asm.imm(X16, u64::from(aux));
            self.asm.put(a::cmp(W, X12, X16, Shift::Lsl, 0));
        }
        self.asm.b_cond(Cond::Ne, slow);
        self.asm.mem(IntMem::LdrW, X12, X9, SITE_VERSION);
        self.asm.put(a::cmn_imm(W, X12, 1, false));
        self.asm.b_cond(Cond::Eq, slow);
        if aux == vm::jit_api::NATIVE_JS_PRIVATE && count == 3 {
            let (helper, done) = (self.asm.label(), self.asm.label());
            self.private_own_read(window, dest, helper, done);
            self.asm.bind(helper);
            self.private_read(window, dest, slow);
            self.asm.bind(done);
            return true;
        }
        let (call, done) = (self.asm.label(), self.asm.label());
        if isinstance && count == 2 {
            self.isinstance(window, dest, call, done);
        }
        if aux == vm::jit_api::NATIVE_JS_PRIVATE && count == 4 {
            let helper = self.asm.label();
            self.private_own_write(window, dest, helper, done);
            self.asm.bind(helper);
            self.private_write(window, dest, call, done);
        }
        if (aux == length || aux == ordinal) && count == 1 {
            let have = self.asm.label();
            self.asm.ldr(X0, BASE, window as i64 * 8);
            self.asm.tag(X2, X0);
            self.asm
                .put(a::logical_imm(Logic::And, X, X3, X0, Value::PAYLOAD_MASK));
            self.asm.cmp_tag(X2, STR_HI);
            if aux == length {
                let (not_str, not_list) = (self.asm.label(), self.asm.label());
                self.asm.b_cond(Cond::Ne, not_str);
                self.asm.ldr(X4, X3, STR_LENGTH);
                self.asm.b(Target::Label(have));
                self.asm.bind(not_str);
                self.asm.cmp_tag(X2, LIST_HI);
                self.asm.b_cond(Cond::Ne, not_list);
                self.asm.ldr(X4, X3, LIST_LEN);
                self.asm.b(Target::Label(have));
                self.asm.bind(not_list);
                self.asm.cmp_tag(X2, TUPLE_HI);
                self.asm.b_cond(Cond::Ne, call);
                self.asm.ldr(X4, X3, TUPLE_LEN);
            } else {
                self.asm.b_cond(Cond::Ne, call);
                self.asm.ldr(X4, X3, STR_LENGTH);
                self.asm.put(a::cmp_imm(X, X4, 1, false));
                self.asm.b_cond(Cond::Ne, call);
                self.asm.mem(IntMem::LdrW, X5, X3, STR_STATE);
                self.asm.put(a::tst_imm(W, X5, u64::from(Str::PREFIX_FLAG)));
                self.asm.b_cond(Cond::Ne, call);
                self.asm.put(a::logical_imm(Logic::And, W, X5, X5, 7));
                self.asm.put(a::cmp_imm(W, X5, 1, false));
                self.asm.b_cond(Cond::Hi, call);
                self.asm.mem(IntMem::Ldrb, X4, X3, STR_DATA);
            }
            self.asm.bind(have);
            // A length or code point is far below 2**46: the immediate int's tag on top.
            self.asm.box_native_int(X4);
            self.asm.str(X4, BASE, dest as i64 * 8);
            self.asm.b(Target::Label(done));
        }
        self.asm.bind(call);
        if aux == vm::jit_api::NATIVE_FUNCTION {
            self.typed_native(pc, len, cached, false, window, count, dest, done);
            self.leaf_native(pc, len, cached, window, window, count, dest, done);
        }
        let native: unsafe extern "C" fn(*mut Thread, Value, *const Value, usize, u32) -> u64 =
            vm::jit_api::native_cached;
        let args = [
            Arg::Reg(X11),
            Arg::Slot(window),
            Arg::Imm(count as u64),
            Arg::Imm(u64::from(aux)),
        ];
        self.call_published(pc, len, native as usize, &args, Some(dest), true);
        self.asm.bind(done);
        true
    }

    /// The `NATIVE_ISINSTANCE` hit of `isinstance(R[window], R[window + 1])` into `R[dest]`,
    /// then `done`, as the interpreter's (baseline code runs only while no tracing function
    /// is active): `type(value) is cls` of two plain heap objects inline, else
    /// [`vm::jit_api::isinstance_cached`]; the cases only the native body decides go to
    /// `call` with the callee back in `x11`.
    fn isinstance(&mut self, window: usize, dest: usize, call: Label, done: Label) {
        let (quick, answer) = (self.asm.label(), self.asm.label());
        self.asm.ldr(X1, BASE, window as i64 * 8);
        self.asm.ldr(X2, BASE, (window as i64 + 1) * 8);
        self.asm.tag(X3, X1);
        self.asm.tag(X4, X2);
        self.asm.cmp_tag(X3, HEAP_HI);
        self.asm.and_cmp_tag(X4, HEAP_HI);
        self.asm.b_cond(Cond::Ne, quick);
        self.asm
            .put(a::logical_imm(Logic::And, X, X3, X1, Value::PAYLOAD_MASK));
        self.asm
            .put(a::logical_imm(Logic::And, X, X4, X2, Value::PAYLOAD_MASK));
        self.asm.ldr(X3, X3, HDR_TY);
        self.asm.put(a::cmp(X, X3, X4, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Ne, quick);
        self.asm.imm(X0, TRUE);
        self.asm.bind(answer);
        self.asm.str(X0, BASE, dest as i64 * 8);
        self.asm.b(Target::Label(done));
        let section = core::mem::replace(&mut self.asm.section, Section::Cold);
        self.asm.bind(quick);
        self.asm.mov(X0, TH);
        let helper: unsafe extern "C" fn(*mut Thread, Value, Value) -> u64 =
            vm::jit_api::isinstance_cached;
        self.asm.imm(X16, (helper as usize) as u64);
        self.asm.put(a::branch_reg(BranchReg::Blr, X16));
        self.asm.imm(X16, Value::MISSING.to_bits());
        self.asm.put(a::cmp(X, X0, X16, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Ne, answer);
        self.asm.ldr(X11, BASE, (window as i64 - 2) * 8);
        self.asm.b(Target::Label(call));
        self.asm.section = section;
    }

    /// The `NATIVE_JS_PRIVATE` read of the three-value window at `window` into `R[dest]`:
    /// a private field or method, or a brand check, answered by `private_cached`; anything
    /// else (a private getter's frame, a failed check) runs the instruction at `slow`.
    fn private_read(&mut self, window: usize, dest: usize, slow: Label) {
        self.asm.add_const(X0, BASE, window as i64 * 8);
        let helper: unsafe extern "C" fn(*const Value) -> u64 = vm::jit_api::private_cached;
        self.asm.imm(X16, (helper as usize) as u64);
        self.asm.put(a::branch_reg(BranchReg::Blr, X16));
        self.asm.imm(X16, Value::MISSING.to_bits());
        self.asm.put(a::cmp(X, X0, X16, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Eq, slow);
        self.asm.str(X0, BASE, dest as i64 * 8);
    }

    /// Locates the own field of a `NATIVE_JS_PRIVATE` window at `window` (selector, receiver,
    /// brand, ...) as `js_runtime::private_fields` finds it, else branches to `miss`: the brand
    /// is a brand object bound to exactly the receiver's class (`Instance`s keep the brand's
    /// elements in fields of their own from the bound field on), the selector an int whose
    /// operation (`x6`, its low bits) the caller checks. Leaves the receiver's object in `x5`
    /// and its element's field at `[x8, 16]` (an `IREF` past the inline values).
    fn private_own_field(&mut self, window: usize, miss: Label) {
        let layout = vm::js_runtime::private_brand_layout();
        self.asm.ldr(X0, BASE, window as i64 * 8);
        self.asm.tag(X6, X0);
        self.asm.cmp_tag(X6, INT_HI);
        self.asm.b_cond(Cond::Ne, miss);
        self.asm.ldr(X1, BASE, (window as i64 + 2) * 8);
        self.asm.tag(X6, X1);
        self.asm.cmp_tag(X6, HEAP_HI);
        self.asm.b_cond(Cond::Ne, miss);
        self.asm.put(a::logical_imm(Logic::And, X, X4, X1, Value::PAYLOAD_MASK));
        self.asm.ldr(X6, X4, objects::native::Native::OPERATIONS_OFFSET as i64);
        self.asm.imm(X16, layout.operations as u64);
        self.asm.put(a::cmp(X, X6, X16, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Ne, miss);
        self.asm.ldr(X2, BASE, (window as i64 + 1) * 8);
        self.asm.tag(X6, X2);
        self.asm.cmp_tag(X6, HEAP_HI);
        self.asm.b_cond(Cond::Ne, miss);
        self.asm.put(a::logical_imm(Logic::And, X, X5, X2, Value::PAYLOAD_MASK));
        self.asm.mem(IntMem::Ldrb, X6, X5, HDR_KIND);
        self.asm.put(a::cmp_imm(W, X6, ObjKind::Instance as u32, false));
        self.asm.b_cond(Cond::Ne, miss);
        // An unbound brand's null owner matches no class.
        self.asm.ldr(X6, X5, HDR_TY);
        self.asm.ldr(X7, X4, layout.owner as i64);
        self.asm.put(a::cmp(X, X6, X7, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Ne, miss);
        // Field `first + slot` after the instance's inline values (`hdr.aux` bits 0..8).
        self.asm.put(a::bitfield_alias(BitfieldAlias::Ubfx, X, X7, X0, 4, 43));
        self.asm.mem(IntMem::LdrW, X6, X4, layout.first as i64);
        self.asm.put(a::add_shifted(AddSub::Add, X, X7, X7, X6, Shift::Lsl, 0));
        self.asm.mem(IntMem::Ldrb, X6, X5, HDR_AUX);
        self.asm.put(a::add_shifted(AddSub::Add, X, X7, X7, X6, Shift::Lsl, 0));
        self.asm.put(a::add_shifted(AddSub::Add, X, X8, X5, X7, Shift::Lsl, 3));
        self.asm.put(a::logical_imm(Logic::And, X, X6, X0, 0xf));
    }

    /// The `NATIVE_JS_PRIVATE` read of the three-value window at `window` into `R[dest]` from
    /// the receiver's own field ([`Self::private_own_field`]), then `done`: a present field or
    /// method, or the brand check of such a receiver; anything else goes to `miss`.
    fn private_own_read(&mut self, window: usize, dest: usize, miss: Label, done: Label) {
        use compiler::opflags::JsPrivateOp;
        let has = self.asm.label();
        self.private_own_field(window, miss);
        self.asm.ldr(X0, X8, 16);
        self.asm.imm(X16, Value::UNBOUND.to_bits());
        self.asm.put(a::cmp_imm(X, X6, JsPrivateOp::Has as u32, false));
        self.asm.b_cond(Cond::Eq, has);
        self.asm.put(a::cmp_imm(X, X6, JsPrivateOp::GetData as u32, false));
        self.asm.b_cond(Cond::Ne, miss);
        self.asm.put(a::cmp(X, X0, X16, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Eq, miss);
        self.asm.str(X0, BASE, dest as i64 * 8);
        self.asm.b(Target::Label(done));
        // `#x in obj` of an instance of the bound class: whether the field is set.
        self.asm.bind(has);
        self.asm.put(a::cmp(X, X0, X16, Shift::Lsl, 0));
        self.asm.put(a::cset(X, X0, Cond::Ne));
        self.asm.imm(X16, FALSE);
        self.asm.put(a::logical_reg(Logic::Orr, X, X0, X0, X16, Shift::Lsl, 0));
        self.asm.str(X0, BASE, dest as i64 * 8);
        self.asm.b(Target::Label(done));
    }

    /// The `NATIVE_JS_PRIVATE` store or declaration of the four-value window at `window` into
    /// the receiver's own field ([`Self::private_own_field`]), its result into `R[dest]`, then
    /// `done`: a store to a present field (the value), or a field or method declaration of an
    /// absent one (`undefined`), whose store needs no barrier work; anything else goes to `miss`.
    fn private_own_write(&mut self, window: usize, dest: usize, miss: Label, done: Label) {
        use compiler::opflags::JsPrivateOp;
        let (declare, store) = (self.asm.label(), self.asm.label());
        self.private_own_field(window, miss);
        self.asm.ldr(X0, X8, 16);
        self.asm.imm(X16, Value::UNBOUND.to_bits());
        self.asm.put(a::cmp_imm(X, X6, JsPrivateOp::SetField as u32, false));
        self.asm.b_cond(Cond::Ne, declare);
        // A store needs the element present.
        self.asm.put(a::cmp(X, X0, X16, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Eq, miss);
        self.asm.ldr(X3, BASE, (window as i64 + 3) * 8);
        self.asm.mov(X0, X3);
        self.asm.b(Target::Label(store));
        // A declaration needs it absent; its result is `undefined`.
        self.asm.bind(declare);
        self.asm.put(a::cmp_imm(X, X6, JsPrivateOp::Field as u32, false));
        self.asm.put(a::ccmp(false, X, X6, CcmpOperand::Imm(JsPrivateOp::Method as u32), 0b0100, Cond::Ne));
        self.asm.b_cond(Cond::Ne, miss);
        self.asm.put(a::cmp(X, X0, X16, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Ne, miss);
        self.asm.ldr(X3, BASE, (window as i64 + 3) * 8);
        self.asm.imm(X0, UNDEFINED);
        self.asm.bind(store);
        self.asm.guard_element_store(X5, X3, miss);
        self.asm.str(X3, X8, 16);
        self.asm.str(X0, BASE, dest as i64 * 8);
        self.asm.b(Target::Label(done));
    }

    /// The `NATIVE_JS_PRIVATE` store or declaration of the four-value window at `window`, its
    /// result into `R[dest]` and then `done`: a field store or a field or method declaration
    /// answered by `private_write_cached` without publishing the frame; anything else (a
    /// record's heap value, a setter, a failed check) goes to `call`, the helper's published
    /// call, with the callee back in `x11`.
    fn private_write(&mut self, window: usize, dest: usize, call: Label, done: Label) {
        self.asm.mov(X0, TH);
        self.asm.add_const(X1, BASE, window as i64 * 8);
        let helper: unsafe extern "C" fn(*mut Thread, *const Value) -> u64 =
            vm::jit_api::private_write_cached;
        self.asm.imm(X16, (helper as usize) as u64);
        self.asm.put(a::branch_reg(BranchReg::Blr, X16));
        self.asm.imm(X16, Value::MISSING.to_bits());
        self.asm.put(a::cmp(X, X0, X16, Shift::Lsl, 0));
        let miss = self.asm.label();
        self.asm.b_cond(Cond::Eq, miss);
        self.asm.str(X0, BASE, dest as i64 * 8);
        self.asm.b(Target::Label(done));
        self.asm.bind(miss);
        self.asm.ldr(X11, BASE, (window as i64 - 2) * 8);
        self.asm.b(Target::Label(call));
    }

    /// Direct exact-arity class construction. `JsNew` caches its first argument (the
    /// class), not the intrinsic, and uses `CONT_JS_NEW` instead of `CONT_INIT`.
    fn call_class(&mut self, pc: usize, len: usize, ins: Ins, site: &CallCache) -> bool {
        let (dest, window) = (ins.a(), ins.b());
        let js = site.aux == vm::jit_api::NATIVE_JS_NEW_CLASS;
        let Some(count) = ins.c().checked_sub(usize::from(js)) else {
            return false;
        };
        let first = window + usize::from(js);
        let init = site.init;
        // The plan holds `init` weakly: nothing of it is read here. The template reads its
        // arity and frame size once the live class's guards proved it current.
        if init.to_bits() >> 47 != FUNC_HI
            || window < abi::FRAME_HEADER_SLOTS
            || (window + 3 + count) * 8 > MAX_SLOT_BYTES
            || count + 1 > 4095
        {
            return false;
        }
        let frame = ((window + 2 + abi::FRAME_HEADER_SLOTS) * 8) as i64;
        let address = core::ptr::from_ref(site).addr() as u64;
        let slow = self.slow(pc, len);
        self.exec_guard(pc, slow);
        self.asm.imm(X9, address);
        if js {
            self.asm.ldr(X10, INTERP, INTERP_JS_NEW);
            self.asm.ldr(X11, BASE, (window as i64 - 2) * 8);
            self.asm.put(a::cmp(X, X10, X11, Shift::Lsl, 0));
            self.asm.b_cond(Cond::Ne, slow);
        }
        let cached_slot = if js { window } else { window - 2 };
        self.asm.ldr(X10, X9, SITE_CACHED);
        self.asm.ldr(X11, BASE, cached_slot as i64 * 8);
        self.asm.put(a::cmp(X, X10, X11, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Ne, slow);
        self.asm.mem(IntMem::LdrW, X12, X9, SITE_AUX);
        if site.aux < 4096 {
            self.asm.put(a::cmp_imm(W, X12, site.aux, false));
        } else {
            self.asm.imm(X16, u64::from(site.aux));
            self.asm.put(a::cmp(W, X12, X16, Shift::Lsl, 0));
        }
        self.asm.b_cond(Cond::Ne, slow);
        self.asm
            .put(a::logical_imm(Logic::And, X, X12, X11, Value::PAYLOAD_MASK));
        self.asm.ldr(X13, X12, HDR_TY);
        self.asm.mem(IntMem::LdrW, X14, X13, TYPE_VERSION);
        self.asm.mem(IntMem::LdrW, X15, X9, SITE_VERSION);
        if js {
            self.asm.put(a::cmn_imm(W, X15, 1, false));
            self.asm.b_cond(Cond::Eq, slow);
        }
        self.asm.put(a::cmp(W, X14, X15, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Ne, slow);
        // Keep the live class version in X1 for the inline NewPlan guard below.
        self.asm.mem(IntMem::LdrW, X1, X12, TYPE_VERSION);
        self.asm.mem(IntMem::LdrW, X15, X9, SITE_CLASS_VERSION);
        self.asm.put(a::cmp(W, X1, X15, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Ne, slow);
        self.asm.ldr(X13, X9, SITE_INIT);
        self.asm.imm(X16, init.to_bits());
        self.asm.put(a::cmp(X, X13, X16, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Ne, slow);
        // `__init__` (live: the current class holds it) takes exactly the arguments; its
        // frame fits the stack. Keep its `KBASE` in X3 across the inline allocation.
        self.asm
            .put(a::logical_imm(Logic::And, X, X13, X13, Value::PAYLOAD_MASK));
        self.asm.ldr(X3, X13, FUNC_KBASE);
        self.asm.mem(IntMem::Ldrh, X15, X3, K_ARITY);
        self.asm.put(a::cmp_imm(W, X15, (count + 1) as u32, false));
        self.asm.b_cond(Cond::Ne, slow);
        self.asm.ldr(X14, X13, FUNC_CODE);
        if js {
            // A class version pins the initializer, not its code. A matching fast arity
            // already proves it linked, fixed positional, non-resumable and not JS_THIS.
            self.asm.mem(IntMem::LdrW, X15, X13, FUNC_VERSION);
            self.asm.cbz(false, W, X15, slow);
            self.asm.mem(IntMem::LdrW, X15, X14, vm::code::Code::FLAGS_OFFSET as i64);
            self.asm.tbz(false, X15, compiler::CodeFlags::JS.bits().trailing_zeros(), slow);
        }
        self.asm.mem(IntMem::LdrW, X14, X14, CODE_FRAMESIZE);
        self.asm.add_const(X15, BASE, frame);
        self.asm
            .put(a::add_shifted(AddSub::Add, X, X14, X15, X14, Shift::Lsl, 3));
        self.asm.ldr(X15, TH, TH_STACK_END);
        self.asm.put(a::cmp(X, X14, X15, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Hi, slow);
        // Keep `TH_DEPTH` in X4 across the inline allocation.
        self.asm.mem(IntMem::LdrW, X4, TH, TH_DEPTH);
        self.asm.mem(IntMem::LdrW, X5, TH, TH_LIMIT);
        self.asm.put(a::cmp(W, X4, X5, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Hs, slow);
        if let Some(plan) = new_plan(self.input, site) {
            // The class at `x12` (version in `x1`): its plan's instance from the size-class cursor.
            let (helper, allocated) = (self.asm.label(), self.asm.label());
            self.asm.imm(X9, plan.addr() as u64);
            self.asm.mem(IntMem::LdrW, X15, X9, NewPlan::VERSION_OFFSET as i64);
            self.asm.put(a::cmp(W, X1, X15, Shift::Lsl, 0));
            self.asm.b_cond(Cond::Ne, helper);
            self.asm.put(a::ldst_pair(
                PairOp::LdpX,
                X13,
                X15,
                PairAddr::Offset(X9, NewPlan::CURSOR_OFFSET as i64),
            ));
            self.asm.put(a::ldst_pair(
                PairOp::LdpX,
                X0,
                X10,
                PairAddr::Offset(X13, gc::Cursor::TOP_OFFSET as i64),
            ));
            self.asm.put(a::cmp(X, X0, X10, Shift::Lsl, 0));
            self.asm.b_cond(Cond::Hs, helper);
            self.asm.put(a::add_shifted(AddSub::Add, X, X10, X0, X15, Shift::Lsl, 0));
            self.asm.str(X10, X13, gc::Cursor::TOP_OFFSET as i64);
            self.asm.put(a::ldst_pair(
                PairOp::LdpX,
                X10,
                X14,
                PairAddr::Offset(X9, NewPlan::HEADER_OFFSET as i64),
            ));
            self.asm.put(a::ldst_pair(PairOp::StpX, X10, X14, PairAddr::Offset(X0, 0)));
            self.asm.imm(X16, HEAP_HI << 47);
            self.asm.put(a::logical_reg(Logic::Orr, X, X0, X0, X16, Shift::Lsl, 0));
            self.asm.bind(allocated);
            let section = core::mem::replace(&mut self.asm.section, Section::Cold);
            self.asm.bind(helper);
            let allocate: unsafe extern "C" fn(*mut Thread, Value, *const Value, usize, *const NewPlan) -> u64 =
                allocate_instance_planned;
            let args = [Arg::Reg(X11), Arg::Slot(first), Arg::Imm(count as u64), Arg::Imm(plan.addr() as u64)];
            self.call_published(pc, len, allocate as usize, &args, None, false);
            self.asm.imm(X2, init.to_bits() & Value::PAYLOAD_MASK);
            self.asm.ldr(X3, X2, FUNC_KBASE);
            self.asm.mem(IntMem::LdrW, X4, TH, TH_DEPTH);
            self.asm.b(Target::Label(allocated));
            self.asm.section = section;
        } else {
            let allocate: unsafe extern "C" fn(*mut Thread, Value, *const Value, usize) -> u64 =
                allocate_instance;
            let args = [Arg::Reg(X11), Arg::Slot(first), Arg::Imm(count as u64)];
            self.call_published(pc, len, allocate as usize, &args, None, false);
            self.asm.imm(X2, init.to_bits() & Value::PAYLOAD_MASK);
            self.asm.ldr(X3, X2, FUNC_KBASE);
            self.asm.mem(IntMem::LdrW, X4, TH, TH_DEPTH);
        }
        // The instance in `x0`, `init`'s `KBASE` in `x3`, and `TH_DEPTH` in `w4`;
        // nothing below can collect before `__init__` runs.
        self.asm.put(a::add_imm(AddSub::Add, W, X4, X4, 1, false));
        self.asm.mem(IntMem::StrW, X4, TH, TH_DEPTH);
        if count == 1 && (window as i64 + 2) * 8 <= 504 {
            self.asm.ldr(X5, BASE, first as i64 * 8);
            self.asm.put(a::ldst_pair(
                PairOp::StpX,
                X0,
                X5,
                PairAddr::Offset(BASE, (window as i64 + 2) * 8),
            ));
        } else {
            for index in (0..count).rev() {
                self.asm.ldr(X5, BASE, (first + index) as i64 * 8);
                self.asm.str(X5, BASE, (window + 3 + index) as i64 * 8);
            }
            self.asm.str(X0, BASE, (window as i64 + 2) * 8);
        }
        self.asm.imm(X5, NONE);
        if (window as i64 - 4) * 8 <= 504 {
            self.asm.put(a::ldst_pair(
                PairOp::StpX,
                X5,
                X0,
                PairAddr::Offset(BASE, (window as i64 - 4) * 8),
            ));
        } else {
            self.asm.str(X0, BASE, (window as i64 - 3) * 8);
            self.asm.str(X5, BASE, (window as i64 - 4) * 8);
        }
        self.asm.add_const(X6, BASE, (window as i64 + 2) * 8);
        self.asm.add_const(X7, KBASE, self.delta(pc + len));
        self.asm.put(a::logical_imm(
            Logic::Orr,
            X,
            X7,
            X7,
            FrameKind::Cont as u64,
        ));
        self.asm.put(a::ldst_pair(
            PairOp::StpX,
            BASE,
            X7,
            PairAddr::Offset(X6, CALLER_BASE),
        ));
        self.asm.imm(X8, init.to_bits());
        let flags = if js { vm::frame::CONT_JS_NEW } else { vm::frame::CONT_INIT };
        let info = FrameInfo::new(dest as u16, flags, 0)
            .to_value()
            .to_bits();
        self.asm.imm(X9, info);
        self.asm.put(a::ldst_pair(
            PairOp::StpX,
            X8,
            X9,
            PairAddr::Offset(X6, FUNC),
        ));
        self.asm.mov(BASE, X6);
        self.enter_callee();
        true
    }

    /// `CALL`/`CALL_METHOD` (and their `PY_EXACT` forms) of an exact Python function taking
    /// exactly the window's values: the frame push of `enter_exact`, then the callee's
    /// entry. A method window with `NoSelf` builds the frame one slot higher (F6). A bound
    /// `method` of such a function gets its receiver prepended: shifted into a plain window,
    /// written into the free `NoSelf` slot of a method window. A call with a receiver
    /// matches the function's receiver arity, any other its fast arity. Other callees and
    /// recursion-limit hits take the generic step.
    fn call(&mut self, pc: usize, len: usize, ins: Ins, method: bool) -> bool {
        let (window, count) = (ins.b(), ins.c());
        let fits = (window + count + 2) * 8 <= MAX_SLOT_BYTES && count + 2 <= 4095;
        if window < 2 || !fits || len != 2 {
            return false;
        }
        let site = self.input.canon[pc + 1].bits() as usize;
        if method && !self.input.code.call_kwnames(site).is_none() {
            return false;
        }
        let js = self.input.code.has_flags(compiler::CodeFlags::JS);
        let slow = if js && self.input.exec_op(pc).is_some_and(|op| op == op.canonical()) {
            self.ic_slow(pc, len)
        } else { self.slow(pc, len) };
        if js {
            // At an exact-arity call site emit only the observed window. Version/arity
            // and CALL_METHOD's live receiver convention are checked before any writes.
            // Other functions and argument layouts can still use the shared frame stub.
            let mut cold = None;
            if matches!(self.input.exec_op(pc), Some(Op::CALL_PY_EXACT | Op::CALL_METHOD_PY_EXACT))
                && let Some(cache) = self.input.code.call_sites().get(site)
                && cache.cached.is_func() && cache.aux <= vm::jit_api::AUX_NO_SELF
            {
                let miss = self.asm.label();
                let no_self = method && cache.aux == vm::jit_api::AUX_NO_SELF;
                if method {
                    self.asm.ldr(X1, BASE, window as i64 * 8);
                    self.asm.imm(X16, NO_SELF);
                    self.asm.put(a::cmp(X, X1, X16, Shift::Lsl, 0));
                    self.asm.b_cond(if no_self { Cond::Ne } else { Cond::Eq }, miss);
                }
                let with_this = method && !no_self;
                self.push_frame(pc, len, ins, window + usize::from(no_self), count + usize::from(with_this),
                    if with_this { K_RECEIVER_ARITY } else { K_ARITY }, miss, miss);
                cold = Some(core::mem::replace(&mut self.asm.section, Section::Cold));
                self.asm.bind(miss);
            }
            self.asm.add_const(X2, KBASE, self.delta(pc + len));
            self.asm.imm(X3, u64::from(ins.bits()));
            self.asm.branch_linked(Far::JsCall(method));
            self.asm.b(Target::Label(slow));
            if let Some(section) = cold { self.asm.section = section; }
            return true;
        }
        let bound = self.asm.label();
        if method {
            let no_self = self.asm.label();
            self.asm.ldr(X1, BASE, window as i64 * 8);
            self.asm.imm(X16, NO_SELF);
            self.asm.put(a::cmp(X, X1, X16, Shift::Lsl, 0));
            self.asm.b_cond(Cond::Eq, no_self);
            self.push_frame(pc, len, ins, window, count + 1, K_RECEIVER_ARITY, slow, slow);
            // A `NoSelf` window and a bound method are out of line: a method call's
            // receiver is in its window when `LOAD_METHOD` found a function.
            let section = core::mem::replace(&mut self.asm.section, Section::Cold);
            self.asm.bind(no_self);
            self.push_frame(pc, len, ins, window + 1, count, K_ARITY, slow, bound);
            self.asm.bind(bound);
            self.push_bound(pc, len, ins, count, slow, false);
            self.asm.section = section;
        } else {
            self.push_frame(pc, len, ins, window, count, K_ARITY, slow, bound);
            let section = core::mem::replace(&mut self.asm.section, Section::Cold);
            self.asm.bind(bound);
            self.push_bound(pc, len, ins, count, slow, true);
            self.asm.section = section;
        }
        true
    }

    /// The frame push of a call whose callee is in `R[B-2]` and whose `nargs` arguments start
    /// at `R[window]`, then the callee's entry; `bound` when the callee is no exact Python
    /// function (`x0` = the callee, `x1` = its tag), `slow` unless its `arity` field
    /// ([`K_ARITY`], or [`K_RECEIVER_ARITY`] when the window starts with a receiver) is
    /// `nargs` and the recursion limit allows it.
    fn push_frame(
        &mut self,
        pc: usize,
        len: usize,
        ins: Ins,
        window: usize,
        nargs: usize,
        arity: i64,
        slow: Label,
        bound: Label,
    ) {
        self.asm.ldr(X0, BASE, (ins.b() as i64 - 2) * 8);
        self.asm.tag(X1, X0);
        self.asm.cmp_tag(X1, FUNC_HI);
        self.asm.b_cond(Cond::Ne, bound);
        self.enter_frame(pc, len, ins, window, nargs, arity, slow, None);
    }

    /// The bound-`method` callee of [`Self::push_frame`] (`x0`, tag in `x1`): its function
    /// must be an exact Python function taking the receiver and the window's `given`
    /// arguments; `shift`: a plain window (arguments move up one slot), else a method
    /// window's `NoSelf` slot at `R[B]` takes the receiver.
    fn push_bound(
        &mut self,
        pc: usize,
        len: usize,
        ins: Ins,
        given: usize,
        slow: Label,
        shift: bool,
    ) {
        self.asm.cmp_tag(X1, HEAP_HI);
        self.asm.b_cond(Cond::Lo, slow);
        self.asm
            .put(a::logical_imm(Logic::And, X, X2, X0, Value::PAYLOAD_MASK));
        self.asm.mem(IntMem::Ldrb, X3, X2, HDR_KIND);
        self.asm
            .put(a::cmp_imm(W, X3, ObjKind::BoundMethod as u32, false));
        self.asm.b_cond(Cond::Ne, slow);
        self.asm.ldr(X9, X2, BoundMethod::RECEIVER_OFFSET as i64);
        self.asm.ldr(X0, X2, BoundMethod::FUNCTION_OFFSET as i64);
        self.asm.tag(X1, X0);
        self.asm.cmp_tag(X1, FUNC_HI);
        self.asm.b_cond(Cond::Ne, slow);
        self.enter_frame(pc, len, ins, ins.b(), given + 1, K_RECEIVER_ARITY, slow, Some(shift));
    }

    /// The common frame push (`x0` = the exact function): the guard of its `arity` field
    /// (see [`Self::push_frame`]), the stack room a receiver shift writes into, the depth;
    /// then the receiver in `x9` (`receiver`: shifted in or into the slot), the header and
    /// the callee's entry.
    fn enter_frame(
        &mut self,
        pc: usize,
        len: usize,
        ins: Ins,
        window: usize,
        nargs: usize,
        arity: i64,
        slow: Label,
        receiver: Option<bool>,
    ) {
        self.asm
            .put(a::logical_imm(Logic::And, X, X2, X0, Value::PAYLOAD_MASK));
        // The callee's `KBASE` stays in `x3` for `enter_callee`.
        self.asm.ldr(X3, X2, FUNC_KBASE);
        self.asm.mem(IntMem::Ldrh, X4, X3, arity);
        self.asm.put(a::cmp_imm(W, X4, nargs as u32, false));
        self.asm.b_cond(Cond::Ne, slow);
        if receiver == Some(true) {
            self.asm.add_const(X5, BASE, ((window + nargs) * 8) as i64);
            self.asm.ldr(X4, TH, TH_STACK_END);
            self.asm.put(a::cmp(X, X5, X4, Shift::Lsl, 0));
            self.asm.b_cond(Cond::Hi, slow);
        }
        self.asm.mem(IntMem::LdrW, X4, TH, TH_DEPTH);
        self.asm.mem(IntMem::LdrW, X5, TH, TH_LIMIT);
        self.asm.put(a::cmp(W, X4, X5, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Hs, slow);
        self.asm.put(a::add_imm(AddSub::Add, W, X4, X4, 1, false));
        self.asm.mem(IntMem::StrW, X4, TH, TH_DEPTH);
        match receiver {
            None => {}
            Some(false) => self.asm.str(X9, BASE, window as i64 * 8),
            Some(true) => {
                for index in (1..nargs).rev() {
                    self.asm.ldr(X5, BASE, (window + index - 1) as i64 * 8);
                    self.asm.str(X5, BASE, (window + index) as i64 * 8);
                }
                self.asm.str(X9, BASE, window as i64 * 8);
            }
        }
        self.asm.add_const(X6, BASE, window as i64 * 8);
        self.asm.add_const(X7, KBASE, self.delta(pc + len));
        self.asm.put(a::ldst_pair(PairOp::StpX, BASE, X7, PairAddr::Offset(X6, CALLER_BASE)));
        let info = FrameInfo::new(ins.a() as u16, 0, nargs as u32)
            .to_value()
            .to_bits();
        self.asm.imm(X8, info);
        self.asm.put(a::ldst_pair(PairOp::StpX, X0, X8, PairAddr::Offset(X6, FUNC)));
        self.asm.mov(BASE, X6);
        self.enter_callee();
    }

    /// Enters the callee whose frame BASE now is, whose function's address is in `x2` and
    /// whose `KBASE` is in `x3`: its
    /// machine code from its `ENTER` when it has some and the tier is still allowed, else the
    /// interpreter at its word 0.
    fn enter_callee(&mut self) {
        self.asm.mov(KBASE, X3);
        let (interpret, uncompiled) = (self.asm.label(), self.asm.label());
        self.asm.mem(IntMem::Ldrb, X17, TH, ALLOWED);
        self.asm.cbz(false, W, X17, interpret);
        // No machine code of this tier: the transfer enters a function-entry trace anchored
        // at word 0, else the interpreter runs the callee.
        self.asm.ldr(X16, KBASE, K_BASELINE);
        self.asm.cbz(false, X, X16, uncompiled);
        self.asm.ldr(X16, X16, record_offsets::ENTRY as i64);
        self.asm.put(a::branch_reg(BranchReg::Br, X16));
        let section = core::mem::replace(&mut self.asm.section, Section::Cold);
        self.asm.bind(interpret);
        self.asm.ldr(X0, KBASE, K_ENTRY);
        self.asm.b(Target::Label(self.to_continue));
        self.asm.bind(uncompiled);
        self.asm.ldr(X0, KBASE, K_ENTRY);
        self.asm.b(Target::Label(self.to_transfer));
        self.asm.section = section;
    }
}

/// An argument of [`Compiler::call_published`].
#[derive(Clone, Copy, Debug)]
enum Arg {
    /// A register's value.
    Reg(Gpr),
    /// The address of `R[index]`.
    Slot(usize),
    /// A constant.
    Imm(u64),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cached_constant_sequences_match_the_encoder() {
        let mut values: Vec<u64> = (0..0x2_0000).collect();
        let mut x = 0x9e37_79b9_7f4a_7c15_u64;
        for _ in 0..20_000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            values.extend([x, x >> 16, x >> 32, !(x >> 16), x & 0xffff_0000_ffff, 1 << (x % 64)]);
        }
        for round in 0..2 {
            for (k, &value) in values.iter().enumerate() {
                let rd = reg(((k + round) % 18) as u8);
                let expected = a::imm_sequence(rd, value).expect("encodable");
                let (words, len) = imm_sequence(rd, value).expect("encodable");
                assert_eq!(&words[..len], expected.words(), "{value:#x} into x{}", (k + round) % 18);
            }
        }
    }
}
