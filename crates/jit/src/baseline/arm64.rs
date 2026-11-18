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

use core::mem::offset_of;

use compiler::CellSource;

use abi::{
    BranchSense, CmpFlags, CmpOp, Entry, FrameInfo, GcHeader, Ins, Kind, ObjKind, Op, Thread, Value,
};
use objects::Type;
use objects::descr::BoundMethod;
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

use super::{
    Assembled, Far, Input, RECOMPILE_MISSES, RuntimeOffsets, STEP_INTERPRET, STEP_TRANSFER, Shared,
    enter_trace, get_iter, instruction_len, list_append, membership, recompile, record_offsets,
    return_pcs, service, step,
};
use crate::emit::arm64::{
    self as a, AddSub, Addr, BranchReg, CcmpOperand, Cond, EmitError, Fpr, Gpr, IndexExt, IntMem,
    Logic, MoveWide, PairAddr, PairOp, Shift, Width,
};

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
const W: Width = Width::W;

/// `Value` bits the templates compare with or store.
const NONE: u64 = Value::NONE.to_bits();
const TRUE: u64 = Value::TRUE.to_bits();
const FALSE: u64 = Value::FALSE.to_bits();
const UNBOUND: u64 = Value::UNBOUND.to_bits();
/// `bits >> 47` of every immediate int.
const INT_HI: u64 = match Value::int(0) {
    Some(zero) => zero.to_bits() >> 47,
    None => 0,
};
/// `bits >> 47` of the tagged space's base (tag 0).
const TAG_BASE: u64 = Value::NAN_BASE >> 47;
/// `bits >> 47` at or above which a value is a heap pointer.
const HEAP_HI: u64 = Value::HEAP_MIN >> 47;
/// `bits >> 47` of an exact Python function.
const FUNC_HI: u64 = TAG_BASE + Kind::Func as u64;
/// `bits >> 47` of an exact dict.
const DICT_HI: u64 = TAG_BASE + Kind::Dict as u64;
/// `bits >> 47` of an exact list.
const LIST_HI: u64 = TAG_BASE + Kind::List as u64;
/// `bits >> 47` of an exact tuple.
const TUPLE_HI: u64 = TAG_BASE + Kind::Tuple as u64;
/// `bits >> 47` of an exact str.
const STR_HI: u64 = TAG_BASE + Kind::Str as u64;
/// `NoSelf`, the method window's empty receiver (F6).
const NO_SELF: u64 = Value::NO_SELF.to_bits();
/// `AttrCache::index` of a plan without a `NoDict` shadow check.
const NO_DICT_FIELD: u32 = u32::MAX;

/// Field offsets the code reads.
const TH_PC: i64 = offset_of!(Thread, pc) as i64;
const TH_BASE: i64 = offset_of!(Thread, base) as i64;
const TH_POLL: i64 = offset_of!(Thread, poll) as i64;
const TH_DEPTH: i64 = offset_of!(Thread, depth) as i64;
const TH_STACK_END: i64 = offset_of!(Thread, stack_end) as i64;
const TH_HIGH_WATER: i64 = offset_of!(Thread, high_water) as i64;
const ALLOWED: i64 = offset_of!(VmThread, baseline_allowed) as i64;
const SLOT_PC: i64 = offset_of!(EntrySlot, pc) as i64;
const SLOT_MCODE: i64 = offset_of!(EntrySlot, mcode) as i64;
const SLOT_RUNNING: i64 = offset_of!(EntrySlot, running) as i64;
const SHARED_RUNNING: i64 = offset_of!(Shared, running) as i64;
const SHARED_WORD: i64 = offset_of!(Shared, word) as i64;
const SITE_CACHED: i64 = offset_of!(CallCache, cached) as i64;
const SITE_VERSION: i64 = offset_of!(CallCache, version) as i64;
const SITE_AUX: i64 = offset_of!(CallCache, aux) as i64;
const SHARED_QUICK: i64 = offset_of!(Shared, quick) as i64;
const SHARED_ENTRIES: i64 = offset_of!(Shared, entries) as i64;
const SHARED_EXITS: i64 = offset_of!(Shared, exits) as i64;
const FUNC_KBASE: i64 = Function::KBASE_OFFSET as i64;
const FUNC_ENTRY: i64 = Function::ENTRY_OFFSET as i64;
const FUNC_ARITY: i64 = Function::FAST_ARITY_OFFSET as i64;
const FUNC_GLOBALS: i64 = Function::GLOBALS_OFFSET as i64;
const FUNC_BUILTINS: i64 = Function::BUILTINS_OFFSET as i64;
const FUNC_CLOSURE: i64 = crate::ir::Field::FuncClosure.offset() as i64;
const CELL_CONTENTS: i64 = crate::ir::Field::CellContents.offset() as i64;
const STR_HASH: i64 = Str::HASH_OFFSET as i64;
const STR_LENGTH: i64 = Str::LENGTH_OFFSET as i64;
const STR_STATE: i64 = Str::STATE_OFFSET as i64;
const STR_DATA: i64 = Str::DATA_OFFSET as i64;
const TH_LIMIT: i64 = offset_of!(Thread, recursion_limit) as i64;
const HDR_TY: i64 = GcHeader::TY_OFFSET as i64;
const HDR_GC: i64 = GcHeader::GC_OFFSET as i64;
const HDR_AUX: i64 = GcHeader::AUX_OFFSET as i64;
const HDR_KIND: i64 = GcHeader::KIND_OFFSET as i64;
/// The first inline value of an `Instance` (right after its header).
const INLINE_VALUES: i64 = GcHeader::SIZE as i64;
const TYPE_VERSION: i64 = offset_of!(Type, version) as i64;
const DICT_KEYS_VERSION: i64 = offset_of!(Dict, keys_version) as i64;
const SEQ_SOURCE: i64 = SeqIter::SEQUENCE_OFFSET as i64;
const SEQ_INDEX: i64 = SeqIter::INDEX_OFFSET as i64;
const LIST_LEN: i64 = List::LEN_OFFSET as i64;
const LIST_ITEMS: i64 = List::ITEMS_OFFSET as i64;
const RANGE_CURRENT: i64 = RangeIter::CURRENT_OFFSET as i64;
const LIST_SORTING: i64 = List::SORTING_OFFSET as i64;
const LIST_CAP: i64 = List::CAP_OFFSET as i64;
const TUPLE_LEN: i64 = Tuple::LEN_OFFSET as i64;
const TUPLE_ITEMS: i64 = Tuple::ITEMS_OFFSET as i64;
const RANGE_STEP: i64 = RangeIter::STEP_OFFSET as i64;
const RANGE_REMAINING: i64 = RangeIter::REMAINING_OFFSET as i64;
/// Header words relative to `BASE`.
const CALLER_BASE: i64 = abi::CALLER_BASE_SLOT as i64 * 8;
const RET: i64 = abi::RET_SLOT as i64 * 8;
const FUNC: i64 = abi::FUNC_SLOT as i64 * 8;
const INFO: i64 = abi::INFO_SLOT as i64 * 8;
/// K-block header words relative to `KBASE`.
const K_BASELINE: i64 = vm::code::KBASE_BASELINE_SLOT as i64 * 8;
const K_HOT: i64 = -7 * 8;
const K_ENTRY_COUNTER: i64 = -8 * 8 + 4;
/// The `FrameInfo` bit of a frame with a frame object (flags bit 15, word bit 31).
const INFO_FRAME_OBJECT_BIT: u32 = 16 + 15;
/// `-RUN_STOP` as an unsigned immediate (`cmn x0, #RUN_STOP_NEG` tests for it).
const RUN_STOP_NEG: u32 = (u64::MAX - vm::jit_api::RUN_STOP + 1) as u32;
/// The largest slot offset a scaled `ldr`/`str` reaches.
const MAX_SLOT_BYTES: usize = 4095 * 8;

const _: () = assert!(size_of::<Entry>() == 8, "dispatch entries are one word");
const _: () = assert!(
    TH_BASE == TH_PC + 8,
    "a generic step loads pc and base as a pair"
);
const _: () = assert!(
    SHARED_RUNNING == 0,
    "slots find the shared block through `running`"
);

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

/// A forward assembler with two sections and labels.
#[derive(Debug)]
struct Asm {
    hot: Vec<u32>,
    cold: Vec<u32>,
    section: Section,
    labels: Vec<Option<(Section, usize)>>,
    fixups: Vec<(Section, usize, Target)>,
    ok: bool,
}

impl Asm {
    fn new() -> Self {
        Self {
            hot: Vec::new(),
            cold: Vec::new(),
            section: Section::Hot,
            labels: Vec::new(),
            fixups: Vec::new(),
            ok: true,
        }
    }

    fn words(&mut self) -> &mut Vec<u32> {
        match self.section {
            Section::Hot => &mut self.hot,
            Section::Cold => &mut self.cold,
        }
    }

    fn label(&mut self) -> Label {
        self.labels.push(None);
        Label(self.labels.len() - 1)
    }

    fn bind(&mut self, label: Label) {
        let at = (self.section, self.words().len());
        self.labels[label.0] = Some(at);
    }

    /// Appends one instruction; an encoding error fails the whole compilation.
    fn put(&mut self, word: Result<u32, EmitError>) {
        match word {
            Ok(word) => self.words().push(word),
            Err(_) => {
                self.ok = false;
                self.words().push(a::brk(0));
            }
        }
    }

    /// Appends a branch encoded with offset 0 and records its target.
    fn branch(&mut self, word: Result<u32, EmitError>, target: Target) {
        let at = (self.section, self.words().len());
        self.put(word);
        self.fixups.push((at.0, at.1, target));
    }

    fn b(&mut self, target: Target) {
        self.branch(a::b(0), target);
    }

    fn b_cond(&mut self, cond: Cond, label: Label) {
        self.branch(a::b_cond(cond, 0), Target::Label(label));
    }

    fn cbz(&mut self, nonzero: bool, w: Width, rt: Gpr, label: Label) {
        self.branch(a::cbz(nonzero, w, rt, 0), Target::Label(label));
    }

    fn tbz(&mut self, nonzero: bool, rt: Gpr, bit: u32, label: Label) {
        self.branch(a::tbz(nonzero, rt, bit, 0), Target::Label(label));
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

    fn imm(&mut self, rd: Gpr, value: u64) {
        match a::imm_sequence(rd, value) {
            Ok(sequence) => {
                for &word in sequence.words() {
                    self.words().push(word);
                }
            }
            Err(error) => self.put(Err(error)),
        }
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
    /// runtime branches (in bytes).
    fn finish(mut self) -> Option<(Vec<u8>, Vec<usize>, Vec<(usize, Far)>)> {
        let hot_len = self.hot.len();
        let position = |at: (Section, usize)| match at.0 {
            Section::Hot => at.1,
            Section::Cold => hot_len + at.1,
        };
        let mut words = core::mem::take(&mut self.hot);
        words.append(&mut self.cold);
        let mut far = Vec::new();
        for &(section, index, target) in &self.fixups {
            let at = position((section, index));
            match target {
                Target::Label(label) => {
                    let to = position(self.labels[label.0]?);
                    let offset = (to as i64 - at as i64) * 4;
                    words[at] = a::with_branch_offset(words[at], offset).ok()?;
                }
                Target::Far(target) => far.push((at * 4, target)),
            }
        }
        if !self.ok {
            return None;
        }
        let labels = self
            .labels
            .iter()
            .map(|label| label.map_or(0, position))
            .collect();
        let bytes = words.iter().flat_map(|word| word.to_le_bytes()).collect();
        Some((bytes, labels, far))
    }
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
    asm.imm(X16, (vm::jit_api::jit_resume as usize) as u64);
    asm.put(a::branch_reg(BranchReg::Br, X16));

    // Move to the code of `x0` in the frame at BASE.
    asm.bind(transfer);
    asm.ldr(X16, BASE, FUNC);
    asm.put(a::logical_imm(Logic::And, X, X16, X16, Value::PAYLOAD_MASK));
    asm.ldr(KBASE, X16, FUNC_KBASE);
    asm.mem(IntMem::Ldrb, X16, TH, ALLOWED);
    asm.cbz(false, W, X16, exit_continue);
    asm.ldr(X16, KBASE, K_BASELINE);
    asm.cbz(false, X, X16, exit_continue);
    asm.ldr(X17, X16, record_offsets::WORDS as i64);
    asm.ldr(X9, X16, record_offsets::NBYTES as i64);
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
    asm.ldr(X0, SHARED, SHARED_WORD);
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
    let recompile_fn: HelperFn = recompile;
    asm.imm(X16, (recompile_fn as usize) as u64);
    asm.put(a::branch_reg(BranchReg::Br, X16));

    // The trace entry's Rust half, likewise.
    asm.bind(trace_stub);
    let trace_fn: HelperFn = enter_trace;
    asm.imm(X16, (trace_fn as usize) as u64);
    asm.put(a::branch_reg(BranchReg::Br, X16));

    let labels = asm.labels.clone();
    let (bytes, positions, far) = asm.finish()?;
    if !far.is_empty() || labels.iter().any(Option::is_none) {
        return None;
    }
    let at = |label: Label| positions[label.0] * 4;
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
        },
    ))
}

/// The signature of the Rust halves [`step`] and [`service`].
type HelperFn =
    unsafe extern "C" fn(*const Shared, *mut Thread, *const Ins, *mut Value, *const Ins) -> u64;

/// Bytes of an activation's native frame: the frame record, then the words a generic step
/// reloads after the stepping handler (which preserves only `fp`), at [`F_SHARED`] ..
/// [`F_KBASE`].
const ACTIVATION: i64 = 80;
/// Activation-frame slot of the shared block (`x19`).
const F_SHARED: i64 = 16;
/// Activation-frame slot of the thread's dispatch table (`x23`).
const F_TABLE: i64 = 24;
/// Activation-frame slot of TH (`x24`).
const F_TH: i64 = 32;
/// Activation-frame slot of the quick-step table (`x26`).
const F_QUICK: i64 = 40;
/// Activation-frame slot of the address of `VmThread::baseline_allowed`.
const F_ALLOWED: i64 = 48;
/// Activation-frame slot where a generic step keeps BASE (then KBASE at [`F_KBASE`]).
const F_BASE: i64 = 56;
/// Activation-frame slot where a generic step keeps KBASE.
const F_KBASE: i64 = 64;
/// The quick-step table register.
const QUICK: Gpr = reg(26);

/// Pushes an activation's frame (`fp` points at it) with the shared block, the dispatch
/// table, TH, the quick-step table and the `baseline_allowed` address in their slots.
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
    asm.add_const(X17, TH, ALLOWED);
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
    asm.str(X17, Gpr::SP, F_ALLOWED);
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
const SAVED_PAIRS: [(u8, u8); 5] = [(19, 20), (21, 22), (23, 24), (25, 26), (27, 28)];

/// One function being compiled.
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
    /// After a generic step that left the driver: `x0` holds the word.
    to_word: Label,
    /// After a generic run that did not reach its stop: `x0` holds `STEP_EXIT` (the boundary
    /// is published) or a driver word.
    to_exited: Label,
    /// The instructions compiled as generic steps, with their (quickened) opcodes.
    generic: Vec<(usize, Op)>,
    /// The generic runs found by the first pass.
    runs: Runs,
    /// Per word: an instruction starts there right after a call ([`return_pcs`]), where the
    /// engine may anchor a re-entry slot.
    returns: Vec<bool>,
}

/// The runs of consecutive generic instructions (design §17 "Generic runs"), indexed by
/// instruction word (one entry past the end).
#[derive(Debug, Default)]
struct Runs {
    /// The word after the run a generic instruction belongs to (0: not generic).
    stop: Vec<usize>,
    /// The canonical quickenable instructions from each generic instruction to its run's
    /// stop (their executions count as inline-cache misses).
    quickening: Vec<u32>,
}

impl Runs {
    /// The runs of the generic instructions `generic` (in word order) of `canon`.
    fn of(canon: &[Ins], generic: &[(usize, Op)]) -> Option<Self> {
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
    fn at(&self, pc: usize) -> Option<(usize, u32)> {
        match self.stop.get(pc) {
            Some(&stop) if stop != 0 => Some((stop, self.quickening[pc])),
            _ => None,
        }
    }
}

/// Compiles the code object `input` describes: a first pass finds the generic instructions,
/// a second one hands each run of them to the interpreter in one generic step
/// (`--baseline-stress` steps each instruction alone).
pub fn assemble(input: &Input<'_>) -> Option<Assembled> {
    let first = compile(input, Runs::default())?;
    if input.stress || first.generic.is_empty() {
        return Some(first);
    }
    let runs = Runs::of(input.canon, &first.generic)?;
    compile(input, runs)
}

/// One pass of [`assemble`] with the generic runs `runs` (empty: every step runs one
/// instruction).
fn compile(input: &Input<'_>, runs: Runs) -> Option<Assembled> {
    let words = input.canon.len();
    let mut asm = Asm::new();
    let pcs: Vec<Label> = (0..=words).map(|_| asm.label()).collect();
    let [to_transfer, to_continue, to_leave, to_word, to_exited] =
        core::array::from_fn(|_| asm.label());
    let mut compiler = Compiler {
        asm,
        input,
        pcs,
        slow: vec![None; words],
        to_transfer,
        to_continue,
        to_leave,
        to_word,
        to_exited,
        generic: Vec::new(),
        runs,
        returns: return_pcs(input.canon),
    };
    compiler.asm.bind(to_transfer);
    compiler.asm.b(Target::Far(Far::Transfer));
    compiler.asm.bind(to_continue);
    compiler.asm.b(Target::Far(Far::ExitContinue));
    compiler.asm.bind(to_leave);
    compiler.asm.b(Target::Far(Far::Leave));
    compiler.asm.bind(to_word);
    compiler.asm.b(Target::Far(Far::ExitWord));
    compiler.asm.bind(to_exited);
    compiler.asm.put(a::cmn_imm(X, X0, 1, false));
    compiler.asm.b_cond(Cond::Ne, to_word);
    compiler.asm.put(a::ldst_pair(
        PairOp::LdpX,
        X0,
        BASE,
        PairAddr::Offset(TH, TH_PC),
    ));
    compiler.asm.b(Target::Far(Far::Transfer));
    let mut starts = Vec::new();
    let mut pc = 0;
    while pc < words {
        let len = instruction_len(input.canon, pc)?;
        if pc + len > words {
            return None;
        }
        starts.push(pc);
        let label = compiler.pcs[pc];
        compiler.asm.bind(label);
        compiler.instruction(pc, len);
        pc += len;
    }
    let end = compiler.pcs[words];
    compiler.asm.bind(end);
    compiler.asm.put(Ok(a::brk(0)));
    let pcs = compiler.pcs.clone();
    let generic = core::mem::take(&mut compiler.generic);
    let (bytes, positions, far) = compiler.asm.finish()?;
    let mut map = vec![0_u32; words];
    for start in starts {
        map[start] = u32::try_from(positions[pcs[start].0] * 4).ok()?;
    }
    Some(Assembled {
        bytes,
        map,
        far,
        generic,
    })
}

impl Compiler<'_, '_> {
    /// The template of the instruction at word `pc`, `len` words long.
    fn instruction(&mut self, pc: usize, len: usize) {
        let ins = self.input.canon[pc];
        let Some(canonical) = ins.op() else {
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
            Op::LOAD_ATTR_DICT | Op::LOAD_ATTR_CLASS | Op::LOAD_ATTR_POLY => {
                self.load_attr(pc, len, ins, op)
            }
            Op::LOAD_METHOD_FUNC | Op::LOAD_METHOD_POLY => self.load_method(pc, len, ins, op),
            Op::STORE_ATTR_DICT => self.store_attr(pc, len, ins),
            Op::ITER_NEXT_LIST => self.iter_list(pc, len, ins, false),
            Op::ITER_NEXT_TUPLE => self.iter_list(pc, len, ins, true),
            Op::CLEAR => self.clear(ins),
            Op::LIST_APPEND => self.list_append(pc, len, ins),
            Op::GET_ITER => self.get_iter(pc, len, ins),
            Op::NOT => self.not(pc, len, ins),
            Op::NEG => self.neg(pc, len, ins),
            Op::UNPACK => self.unpack(pc, len, ins),
            Op::GET_ITEM | Op::GET_ITEM_LIST_INT | Op::GET_ITEM_TUPLE_INT => {
                self.get_item(pc, len, ins, Operand::R(ins.c()))
            }
            Op::GET_ITEM_K => self.get_item(pc, len, ins, Operand::K(ins.c())),
            Op::SET_ITEM | Op::SET_ITEM_LIST_INT => self.set_item(pc, len, ins),
            Op::ITER_NEXT_RANGE => self.iter_range(pc, len, ins),
            Op::LOAD_GLOBAL_CACHED => self.load_global(pc, len, ins),
            Op::CALL | Op::CALL_PY_EXACT if !self.input.deopt => self.call(pc, len, ins, false),
            Op::CALL_METHOD_NATIVE if !self.input.deopt => self.call_native_method(pc, len, ins),
            Op::CALL_METHOD | Op::CALL_METHOD_PY_EXACT if !self.input.deopt => {
                self.call(pc, len, ins, true)
            }
            Op::RETURN => self.ret(pc, len, Some(ins.a())),
            Op::RETURN_NONE => self.ret(pc, len, None),
            Op::ENTER => self.enter(pc, len),
            Op::RESUME => self.store_bits(ins.a(), NONE),
            Op::LOAD_CELL => self.load_cell(pc, len, ins),
            _ => Arith::of(op).is_some_and(|(arith, form)| {
                let operands = match form {
                    Form::Vv => (Operand::R(ins.b()), Operand::R(ins.c())),
                    Form::Vk => (Operand::R(ins.b()), Operand::K(ins.c())),
                    Form::Kv => (Operand::K(ins.c()), Operand::R(ins.b())),
                };
                self.arith(pc, len, ins.a(), operands, arith)
            }),
        };
        if !done {
            self.generic.push((pc, op));
            self.generic_run(pc, len, op);
        }
    }

    /// The generic instruction at `pc` (quickened opcode `op`) and the rest of its run in one
    /// step, then the run's stop. Canonical forms that quicken later count their executions
    /// as misses first, so a site that specialises after compilation gets its template on
    /// recompilation.
    fn generic_run(&mut self, pc: usize, len: usize, op: Op) {
        let (stop, quickening) = self
            .runs
            .at(pc)
            .unwrap_or((pc + len, u32::from(quickens(op))));
        if quickening > 0 {
            self.count_misses(pc, quickening);
        }
        self.emit_step(pc, len, false, stop);
        if stop != pc + len {
            self.asm.b(Target::Label(self.pcs[stop]));
        }
    }

    /// Adds `count` to the inline-cache misses; crossing [`RECOMPILE_MISSES`] compiles the code
    /// again before the instruction at `pc` runs.
    fn count_misses(&mut self, pc: usize, count: u32) {
        let count = count.min(4095);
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
        if self.asm.section == Section::Cold {
            // Already out of line (a slow path): the call follows, skipped when not crossing.
            let counted = self.asm.label();
            self.asm.b_cond(Cond::Hs, counted);
            self.recompile_call(pc);
            self.asm.bind(counted);
            return;
        }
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
        self.asm.mov(X0, SHARED);
        self.asm.mov(X1, TH);
        self.asm.add_const(X2, KBASE, self.delta(pc));
        self.asm.mov(X3, BASE);
        self.asm.mov(X4, Gpr::ZR);
        self.asm.branch(a::bl(0), Target::Far(Far::Recompile));
        self.asm.b(Target::Label(self.to_leave));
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
                let op = self.input.exec_op(at).or(self.input.canon[at].op());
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
    /// driver (`to_exited`). An anchor byte at a loop header, the entry or a call's return address
    /// runs its canonical word instead (no saved-byte lookup).
    fn quick_step(&mut self, pc: usize, stop: usize) {
        self.asm.add_const(HPC, KBASE, self.delta(pc) + 4);
        self.asm.mem(IntMem::LdrW, INS, HPC, -4);
        let loops = self.input.code.loops();
        let header = pc == 0
            || self.returns[pc]
            || loops.contains(&(pc as u32))
            || (pc > 0 && loops.contains(&(pc as u32 - 1)));
        if header {
            let plain = self.asm.label();
            self.asm.put(a::logical_imm(Logic::And, W, X16, INS, 0xff));
            let jloop = u32::from(vm::jit_api::JLOOP);
            self.asm
                .put(a::add_imm(AddSub::Sub, W, X17, X16, jloop, false));
            self.asm.put(a::cmp_imm(W, X17, 2, false));
            self.asm.b_cond(Cond::Hi, plain);
            self.asm.imm(INS, u64::from(self.input.canon[pc].bits()));
            self.asm.bind(plain);
        }
        self.asm.put(a::logical_imm(Logic::And, W, X16, INS, 0xff));
        self.asm.put(a::ldst(
            IntMem::LdrX,
            X16,
            Addr::Index(QUICK, X16, IndexExt::Lsl, true),
        ));
        self.asm.add_const(TABLE, KBASE, self.delta(stop));
        self.asm.put(a::ldst_pair(
            PairOp::StpX,
            BASE,
            KBASE,
            PairAddr::Offset(Gpr::FP, F_BASE),
        ));
        self.asm.put(a::branch_reg(BranchReg::Blr, X16));
        let shared = PairAddr::Offset(Gpr::FP, F_SHARED);
        self.asm
            .put(a::ldst_pair(PairOp::LdpX, SHARED, TABLE, shared));
        self.asm.put(a::ldst_pair(
            PairOp::LdpX,
            TH,
            QUICK,
            PairAddr::Offset(Gpr::FP, F_TH),
        ));
        self.asm.put(a::ldst_pair(
            PairOp::LdpX,
            BASE,
            KBASE,
            PairAddr::Offset(Gpr::FP, F_BASE),
        ));
        let exited = self.to_exited;
        self.asm.put(a::cmn_imm(X, X0, RUN_STOP_NEG, false));
        self.asm.b_cond(Cond::Ne, exited);
    }

    /// The instruction's slow path: its generic step in the cold section, together with the
    /// generic run that follows it, then the instruction after them.
    fn slow(&mut self, pc: usize, len: usize) -> Label {
        if let Some(label) = self.slow[pc] {
            return label;
        }
        let (stop, quickening) = self.runs.at(pc + len).unwrap_or((pc + len, 0));
        let label = self.asm.label();
        let section = core::mem::replace(&mut self.asm.section, Section::Cold);
        self.asm.bind(label);
        if quickening > 0 {
            self.count_misses(pc, quickening);
        }
        self.emit_step(pc, len, true, stop);
        let next = self.pcs[stop];
        self.asm.b(Target::Label(next));
        self.asm.section = section;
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
        self.asm.mem(IntMem::LdrW, X10, X9, 0);
        self.asm.put(a::add_imm(AddSub::Add, W, X10, X10, 1, false));
        self.asm.mem(IntMem::StrW, X10, X9, 0);
        self.asm.imm(X16, u64::from(RECOMPILE_MISSES));
        self.asm.put(a::cmp(W, X10, X16, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Ne, slow);
        self.recompile_call(pc);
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
            self.asm.put(a::add_imm(AddSub::Sub, W, X11, X10, 1, false));
            self.asm.mem(IntMem::Strh, X11, X9, slot);
            self.asm.put(a::cmp_imm(W, X10, 1, false));
            self.asm.b_cond(Cond::Eq, service);
        }
        self.asm.mem(IntMem::LdrW, X12, TH, TH_POLL);
        self.asm.cbz(true, W, X12, service);
        let header = self.asm.label();
        self.asm.bind(header);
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
        self.asm.mov(X4, Gpr::ZR);
        self.asm.branch(a::bl(0), Target::Far(Far::EnterTrace));
        let leave = self.to_leave;
        self.asm.cbz(true, X, X0, leave);
        self.asm.b(Target::Label(self.pcs[target]));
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
        true
    }

    /// `R[dest] = bits`.
    fn store_bits(&mut self, dest: usize, bits: u64) -> bool {
        if dest * 8 > MAX_SLOT_BYTES {
            return false;
        }
        self.asm.imm(X0, bits);
        self.asm.str(X0, BASE, dest as i64 * 8);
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

    /// Branches on the truth of the value in `x0` for bools, `None`, immediate ints and exact
    /// lists and tuples (whose length cannot be overridden); `slow` for anything else.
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
        self.asm.put(a::shift_imm(Shift::Lsr, X, X2, X0, 47));
        self.asm.imm(X16, INT_HI);
        self.asm.put(a::cmp(X, X2, X16, Shift::Lsl, 0));
        let not_int = self.asm.label();
        self.asm.b_cond(Cond::Ne, not_int);
        self.asm.put(a::shift_imm(Shift::Lsl, X, X2, X0, 17));
        self.asm.cbz(false, X, X2, falsy);
        self.asm.b(Target::Label(truthy));
        // Exact lists and tuples: true when non-empty (their length cannot be overridden).
        self.asm.bind(not_int);
        let tuple = self.asm.label();
        self.asm
            .put(a::logical_imm(Logic::And, X, X3, X0, Value::PAYLOAD_MASK));
        self.asm.imm(X16, LIST_HI);
        self.asm.put(a::cmp(X, X2, X16, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Ne, tuple);
        self.asm.ldr(X4, X3, LIST_LEN);
        self.asm.cbz(false, X, X4, falsy);
        self.asm.b(Target::Label(truthy));
        self.asm.bind(tuple);
        self.asm.imm(X16, TUPLE_HI);
        self.asm.put(a::cmp(X, X2, X16, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Ne, slow);
        self.asm.ldr(X4, X3, TUPLE_LEN);
        self.asm.cbz(false, X, X4, falsy);
        self.asm.b(Target::Label(truthy));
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
        let cond = match flags.op() {
            CmpOp::Eq | CmpOp::Is => Cond::Eq,
            CmpOp::Ne | CmpOp::IsNot => Cond::Ne,
            CmpOp::Lt => Cond::Lt,
            CmpOp::Le => Cond::Le,
            CmpOp::Gt => Cond::Gt,
            CmpOp::Ge => Cond::Ge,
            CmpOp::In | CmpOp::NotIn => {
                return self.branch_membership(pc, len, ins, constant, flags.op(), target);
            }
        };
        let cond = if flags.sense() == BranchSense::IfFalse {
            cond.invert()
        } else {
            cond
        };
        let right = if constant {
            Operand::K(ins.b())
        } else {
            Operand::R(ins.b())
        };
        let slow = self.slow(pc, len);
        let taken = self.taken(pc, target);
        if !self.load(X0, Operand::R(ins.a())) || !self.load(X1, right) {
            return false;
        }
        if flags.op().is_ordering() {
            let mixed = self.asm.label();
            let float_cond = match flags.op() {
                // Ordered-false on NaN: `<` is `mi`, `<=` `ls`, `>` `gt`, `>=` `ge`; their
                // inversions (branch when false) are true on NaN.
                CmpOp::Lt => Cond::Mi,
                CmpOp::Le => Cond::Ls,
                CmpOp::Gt => Cond::Gt,
                CmpOp::Ge => Cond::Ge,
                CmpOp::Eq => Cond::Eq,
                _ => Cond::Ne,
            };
            let float_cond = if flags.sense() == BranchSense::IfFalse {
                float_cond.invert()
            } else {
                float_cond
            };
            self.asm.put(a::shift_imm(Shift::Lsr, X, X2, X0, 47));
            self.asm.put(a::shift_imm(Shift::Lsr, X, X3, X1, 47));
            self.asm.imm(X16, INT_HI);
            self.asm.put(a::cmp(X, X2, X16, Shift::Lsl, 0));
            self.asm
                .put(a::ccmp(false, X, X3, CcmpOperand::Reg(X16), 0, Cond::Eq));
            self.asm.b_cond(Cond::Ne, mixed);
            self.asm.put(a::shift_imm(Shift::Lsl, X, X4, X0, 17));
            self.asm.put(a::shift_imm(Shift::Lsl, X, X5, X1, 17));
            self.asm.put(a::cmp(X, X4, X5, Shift::Lsl, 0));
            self.asm.b_cond(cond, taken);
            let next = self.pcs[pc + len];
            self.asm.b(Target::Label(next));
            self.asm.bind(mixed);
            if matches!(flags.op(), CmpOp::Eq | CmpOp::Ne) {
                let on_equal = (flags.op() == CmpOp::Eq) == (flags.sense() != BranchSense::IfFalse);
                let (equal, unequal) = if on_equal {
                    (taken, next)
                } else {
                    (next, taken)
                };
                self.string_equality(equal, unequal, slow);
            }
            self.to_double(X0, X2, D0, slow);
            self.to_double(X1, X3, D1, slow);
            self.asm.put(Ok(a::fcmp(false, D0, Some(D1))));
            self.asm.b_cond(float_cond, taken);
            return true;
        } else {
            self.asm.put(a::cmp(X, X0, X1, Shift::Lsl, 0));
        }
        self.asm.b_cond(cond, taken);
        true
    }

    /// `BR_CMP` with `in`/`not in` (`op`): an exact dict, set or frozenset container and a key
    /// they settle without Python decide through [`membership`] (no allocation, no Python, so
    /// nothing is published); anything else takes the generic step.
    fn branch_membership(
        &mut self,
        pc: usize,
        len: usize,
        ins: Ins,
        constant: bool,
        op: CmpOp,
        target: usize,
    ) -> bool {
        let Some(flags) = CmpFlags::from_u8(ins.c() as u8) else {
            return false;
        };
        let right = if constant {
            Operand::K(ins.b())
        } else {
            Operand::R(ins.b())
        };
        let slow = self.slow(pc, len);
        let taken = self.taken(pc, target);
        if !self.load(X1, Operand::R(ins.a())) || !self.load(X2, right) {
            return false;
        }
        self.asm.mov(X0, TH);
        let probe: unsafe extern "C" fn(*mut Thread, Value, Value) -> u64 = membership;
        self.asm.imm(X16, (probe as usize) as u64);
        self.asm.put(a::branch_reg(BranchReg::Blr, X16));
        self.asm.put(a::cmp_imm(X, X0, 2, false));
        self.asm.b_cond(Cond::Eq, slow);
        // Taken when the outcome (found, negated by `not in`) matches the branch sense.
        let on_found = (op == CmpOp::In) == (flags.sense() != BranchSense::IfFalse);
        self.asm.cbz(on_found, X, X0, taken);
        true
    }

    /// `x0 == x1` for two exact strings (tags in `x2`/`x3`), as the interpreter's
    /// `quick_string_equality`: the same object, different lengths, two single code units of
    /// width one, or two computed hashes that differ decide; other string pairs take `slow`.
    /// Falls through, with `x0`..`x3` and `x16` kept, unless both are exact strings.
    fn string_equality(&mut self, equal: Label, unequal: Label, slow: Label) {
        let strings = self.asm.label();
        // `x16` keeps `INT_HI` for `to_double` after the fall-through.
        self.asm.imm(X17, STR_HI);
        self.asm.put(a::cmp(X, X2, X17, Shift::Lsl, 0));
        self.asm
            .put(a::ccmp(false, X, X3, CcmpOperand::Reg(X17), 0, Cond::Eq));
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
        let slow = self.slow(pc, len);
        if !self.load(X0, left) || !self.load(X1, right) {
            return false;
        }
        let mixed = self.asm.label();
        let store = self.asm.label();
        self.asm.put(a::shift_imm(Shift::Lsr, X, X2, X0, 47));
        self.asm.put(a::shift_imm(Shift::Lsr, X, X3, X1, 47));
        self.asm.imm(X16, INT_HI);
        if op != Arith::TrueDiv {
            self.asm.put(a::cmp(X, X2, X16, Shift::Lsl, 0));
            self.asm
                .put(a::ccmp(false, X, X3, CcmpOperand::Reg(X16), 0, Cond::Eq));
            let int_only = op.int_only();
            self.asm
                .b_cond(Cond::Ne, if int_only { slow } else { mixed });
            self.asm.put(a::shift_imm(Shift::Lsl, X, X4, X0, 17));
            self.asm.put(a::shift_imm(Shift::Lsl, X, X5, X1, 17));
            if matches!(op, Arith::Mod | Arith::FloorDiv) {
                // Floored division of the sign-extended payloads (Python's sign rules): the
                // truncated quotient and remainder, corrected by one when the remainder is
                // nonzero and its sign differs from the divisor's. A zero divisor and the one
                // quotient beyond the range (-2**46 // -1) take the generic step.
                self.asm.put(a::shift_imm(Shift::Asr, X, X4, X4, 17));
                self.asm.put(a::shift_imm(Shift::Asr, X, X5, X5, 17));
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
                } else {
                    self.asm.put(a::shift_imm(Shift::Lsl, X, X8, X6, 17));
                    self.asm.put(a::shift_imm(Shift::Asr, X, X8, X8, 17));
                    self.asm.put(a::cmp(X, X8, X6, Shift::Lsl, 0));
                    self.asm.b_cond(Cond::Ne, slow);
                }
                self.asm
                    .put(a::logical_imm(Logic::And, X, X6, X6, Value::PAYLOAD_MASK));
            } else if matches!(op, Arith::Lshift | Arith::Rshift) {
                // Sign-extended payloads; a negative count raises and counts past the payload
                // are rare: both take the generic step. `<<` must lose no bit (64, then 47).
                self.asm.put(a::shift_imm(Shift::Asr, X, X4, X4, 17));
                self.asm.put(a::shift_imm(Shift::Asr, X, X5, X5, 17));
                self.asm.tbz(true, X5, 63, slow);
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
                    self.asm.put(a::shift_imm(Shift::Lsl, X, X8, X6, 17));
                    self.asm.put(a::shift_imm(Shift::Asr, X, X8, X8, 17));
                    self.asm.put(a::cmp(X, X8, X6, Shift::Lsl, 0));
                    self.asm.b_cond(Cond::Ne, slow);
                }
                self.asm
                    .put(a::logical_imm(Logic::And, X, X6, X6, Value::PAYLOAD_MASK));
            } else if int_only {
                // Same tags: `&` and `|` keep them, `^` clears them (restored below).
                let logic = match op {
                    Arith::And => Logic::And,
                    Arith::Or => Logic::Orr,
                    _ => Logic::Eor,
                };
                self.asm
                    .put(a::logical_reg(logic, X, X6, X0, X1, Shift::Lsl, 0));
                self.asm
                    .put(a::logical_imm(Logic::And, X, X6, X6, Value::PAYLOAD_MASK));
            } else if op == Arith::Mul {
                // Sign-extended payloads; the product must fit 64 bits, then 47.
                self.asm.put(a::shift_imm(Shift::Asr, X, X4, X4, 17));
                self.asm.put(a::shift_imm(Shift::Asr, X, X5, X5, 17));
                self.asm.put(a::mul(X, X6, X4, X5));
                self.asm.put(a::mulh(true, X7, X4, X5));
                self.asm.put(a::cmp(X, X7, X6, Shift::Asr, 63));
                self.asm.b_cond(Cond::Ne, slow);
                self.asm.put(a::shift_imm(Shift::Lsl, X, X7, X6, 17));
                self.asm.put(a::shift_imm(Shift::Asr, X, X7, X7, 17));
                self.asm.put(a::cmp(X, X7, X6, Shift::Lsl, 0));
                self.asm.b_cond(Cond::Ne, slow);
                self.asm
                    .put(a::logical_imm(Logic::And, X, X6, X6, Value::PAYLOAD_MASK));
            } else {
                let alu = if op == Arith::Add {
                    AddSub::Adds
                } else {
                    AddSub::Subs
                };
                self.asm
                    .put(a::add_shifted(alu, X, X6, X4, X5, Shift::Lsl, 0));
                self.asm.b_cond(Cond::Vs, slow);
                self.asm.put(a::shift_imm(Shift::Lsr, X, X6, X6, 17));
            }
            self.asm
                .put(a::logical_reg(Logic::Orr, X, X6, X6, X16, Shift::Lsl, 47));
            self.asm.b(Target::Label(store));
        }
        self.asm.bind(mixed);
        if op.int_only() {
            self.asm.bind(store);
            self.asm.str(X6, BASE, dest as i64 * 8);
            return true;
        }
        self.to_double(X0, X2, D0, slow);
        self.to_double(X1, X3, D1, slow);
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
        self.asm.bind(store);
        self.asm.str(X6, BASE, dest as i64 * 8);
        true
    }

    /// `double = number` for the value in `value` whose `bits >> 47` is in `tag` (x16 holds
    /// `INT_HI`): an immediate int converted exactly, a float as is; else `slow`.
    fn to_double(&mut self, value: Gpr, tag: Gpr, double: Fpr, slow: Label) {
        let int = self.asm.label();
        let done = self.asm.label();
        self.asm.put(a::cmp(X, tag, X16, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Eq, int);
        self.asm.b_cond(Cond::Hi, slow);
        self.asm.put(a::fmov_from_gpr(double, value));
        self.asm.b(Target::Label(done));
        self.asm.bind(int);
        self.asm.put(a::shift_imm(Shift::Lsl, X, X17, value, 17));
        self.asm.put(a::shift_imm(Shift::Asr, X, X17, X17, 17));
        self.asm.put(a::int_to_fp(true, X, double, X17));
        self.asm.bind(done);
    }

    /// `RETURN`/`RETURN_NONE` from a `PY` frame without a frame object; other frames take the
    /// generic step.
    fn ret(&mut self, pc: usize, len: usize, source: Option<usize>) -> bool {
        let slow = self.slow(pc, len);
        match source {
            Some(source) => {
                if !self.load(X0, Operand::R(source)) {
                    return false;
                }
            }
            None => self.asm.imm(X0, NONE),
        }
        self.asm.ldr(X9, BASE, RET);
        self.asm.put(a::tst_imm(X, X9, 3));
        self.asm.b_cond(Cond::Ne, slow);
        self.asm.ldr(X10, BASE, INFO);
        self.asm.tbz(true, X10, INFO_FRAME_OBJECT_BIT, slow);
        self.asm.ldr(X11, BASE, CALLER_BASE);
        self.asm
            .put(a::logical_imm(Logic::And, X, X12, X10, 0xffff));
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
        self.asm.b(Target::Label(self.to_transfer));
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
        let slow = self.slow(pc, len);
        if self.input.counters {
            self.asm.mem(IntMem::Ldrh, X9, KBASE, K_ENTRY_COUNTER);
            self.asm.put(a::cmp_imm(W, X9, 1, false));
            self.asm.b_cond(Cond::Eq, slow);
        }
        self.asm.add_const(
            X10,
            BASE,
            ((framesize + abi::FRAME_HEADER_SLOTS) * 8) as i64,
        );
        self.asm.ldr(X11, TH, TH_STACK_END);
        self.asm.put(a::cmp(X, X10, X11, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Hi, slow);
        let header = (abi::FRAME_HEADER_SLOTS * 8) as u32;
        self.asm
            .put(a::add_imm(AddSub::Sub, X, X10, X10, header, false));
        self.asm.ldr(X11, TH, TH_HIGH_WATER);
        self.asm.put(a::cmp(X, X10, X11, Shift::Lsl, 0));
        let low = self.asm.label();
        self.asm.b_cond(Cond::Ls, low);
        self.asm.str(X10, TH, TH_HIGH_WATER);
        self.asm.bind(low);
        if first < locals {
            self.asm.imm(X12, UNBOUND);
            for slot in first..locals {
                self.asm.str(X12, BASE, slot as i64 * 8);
            }
        }
        if self.input.counters {
            self.asm.put(a::add_imm(AddSub::Sub, W, X9, X9, 1, false));
            self.asm.mem(IntMem::Strh, X9, KBASE, K_ENTRY_COUNTER);
        }
        true
    }
}

impl Compiler<'_, '_> {
    /// Loads the object in `R[source]` into `x0`, branches to `slow` unless it is a heap
    /// value, and leaves its address in `x2` and its type's version in `w4`.
    fn heap_version(&mut self, source: usize, slow: Label) -> bool {
        if !self.load(X0, Operand::R(source)) {
            return false;
        }
        self.asm.put(a::shift_imm(Shift::Lsr, X, X1, X0, 47));
        self.asm.imm(X16, HEAP_HI);
        self.asm.put(a::cmp(X, X1, X16, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Lo, slow);
        self.asm
            .put(a::logical_imm(Logic::And, X, X2, X0, Value::PAYLOAD_MASK));
        self.asm.ldr(X3, X2, HDR_TY);
        self.asm.mem(IntMem::LdrW, X4, X3, TYPE_VERSION);
        true
    }

    /// Branches to `to` when `w4` is `version`.
    fn on_version(&mut self, version: u32, to: Label) {
        self.asm.imm(X16, u64::from(version));
        self.asm.put(a::cmp(W, X4, X16, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Eq, to);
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
        self.asm.put(a::shift_imm(Shift::Lsr, W, X5, X5, 8));
        self.asm.put(a::logical_imm(Logic::And, W, X5, X5, 0xff));
        self.asm.put(a::cmp_imm(W, X5, index, false));
        self.asm.b_cond(Cond::Ls, slow);
    }

    /// The hits of a monomorphic or polymorphic attribute site: `(version, hit)` pairs.
    fn plans(&self, op: Op, site: usize) -> Option<Vec<(u32, Hit)>> {
        let record = self.input.code.attr_sites().get(site)?;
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

    /// The guard chain of `plans` on the object in `R[source]`: each hit leaves its value in
    /// `x6` and continues at `done`; no match takes `slow`.
    fn attr_chain(
        &mut self,
        source: usize,
        plans: &[(u32, Hit)],
        slow: Label,
        done: Label,
    ) -> bool {
        if !self.heap_version(source, slow) {
            return false;
        }
        let arms: Vec<Label> = plans.iter().map(|_| self.asm.label()).collect();
        for (&(version, _), &arm) in plans.iter().zip(&arms) {
            self.on_version(version, arm);
        }
        self.asm.b(Target::Label(slow));
        for (&(_, hit), &arm) in plans.iter().zip(&arms) {
            self.asm.bind(arm);
            match hit {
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
                    if field > 4000 {
                        return false;
                    }
                    self.asm.mem(IntMem::Ldrb, X5, X2, HDR_KIND);
                    self.asm
                        .put(a::cmp_imm(W, X5, ObjKind::Instance as u32, false));
                    self.asm.b_cond(Cond::Ne, slow);
                    // The trailing fields follow the inline slots (`capacity` of them).
                    self.asm.mem(IntMem::LdrW, X5, X2, HDR_AUX);
                    self.asm.put(a::logical_imm(Logic::And, W, X5, X5, 0xff));
                    self.asm
                        .put(a::add_shifted(AddSub::Add, X, X7, X2, X5, Shift::Lsl, 3));
                    self.asm.ldr(X7, X7, INLINE_VALUES + i64::from(field) * 8);
                    self.asm.imm(X16, UNBOUND);
                    self.asm.put(a::cmp(X, X7, X16, Shift::Lsl, 0));
                    self.asm.b_cond(Cond::Ne, slow);
                    self.asm.imm(X6, bits);
                }
            }
            self.asm.b(Target::Label(done));
        }
        true
    }

    /// `LOAD_ATTR_DICT`, `LOAD_ATTR_CLASS` (instance receivers), `LOAD_ATTR_POLY`.
    fn load_attr(&mut self, pc: usize, len: usize, ins: Ins, op: Op) -> bool {
        let Some(plans) = self.plans(op, ins.c()) else {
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
        let Some(plans) = self.plans(op, ins.c()) else {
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
        let (version, index) = (record.type_version, record.index);
        if !versioned(version) || index > 4095 || ins.a() * 8 > MAX_SLOT_BYTES {
            return false;
        }
        let slow = self.ic_slow(pc, len);
        let hit = self.asm.label();
        if !self.heap_version(ins.b(), slow) {
            return false;
        }
        self.on_version(version, hit);
        self.asm.b(Target::Label(slow));
        self.asm.bind(hit);
        self.asm.ldr(X7, BASE, ins.a() as i64 * 8);
        self.guard_element_store(X2, X7, slow);
        // `used > index`: overwrite a set slot; `used == index < limit`: append the next
        // slot (`Instance::store_appended` without a gap: the value, then `used` + 1).
        let (overwrite, done) = (self.asm.label(), self.asm.label());
        self.asm.mem(IntMem::LdrW, X5, X2, HDR_AUX);
        self.asm.put(a::shift_imm(Shift::Lsr, W, X6, X5, 8));
        self.asm.put(a::logical_imm(Logic::And, W, X6, X6, 0xff));
        self.asm.put(a::cmp_imm(W, X6, index, false));
        self.asm.b_cond(Cond::Hi, overwrite);
        self.asm.b_cond(Cond::Ne, slow);
        self.asm.put(a::shift_imm(Shift::Lsr, W, X6, X5, 16));
        self.asm.put(a::logical_imm(Logic::And, W, X6, X6, 0xff));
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

    /// `LOAD_CELL`: `R[A]` = the contents of cell `D`, a frame slot's cell or an entry of the
    /// running function's closure (`ops::data::resolve_cell`); an empty cell takes the
    /// generic step, which raises.
    fn load_cell(&mut self, pc: usize, len: usize, ins: Ins) -> bool {
        let dest = ins.a();
        let Some(desc) = self.input.code.cells().get(ins.d()).copied() else {
            return false;
        };
        if dest * 8 > MAX_SLOT_BYTES {
            return false;
        }
        let slow = self.slow(pc, len);
        match desc.source {
            CellSource::Slot(slot) => {
                if !self.load(X0, Operand::R(slot as usize)) {
                    return false;
                }
            }
            CellSource::Closure(entry) => {
                self.asm.ldr(X0, BASE, FUNC);
                self.asm
                    .put(a::logical_imm(Logic::And, X, X0, X0, Value::PAYLOAD_MASK));
                self.asm.ldr(X0, X0, FUNC_CLOSURE);
                self.asm
                    .put(a::logical_imm(Logic::And, X, X0, X0, Value::PAYLOAD_MASK));
                self.asm.ldr(X0, X0, TUPLE_ITEMS + i64::from(entry) * 8);
            }
        }
        self.asm
            .put(a::logical_imm(Logic::And, X, X0, X0, Value::PAYLOAD_MASK));
        self.asm.ldr(X1, X0, CELL_CONTENTS);
        self.asm.imm(X16, UNBOUND);
        self.asm.put(a::cmp(X, X1, X16, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Eq, slow);
        self.asm.str(X1, BASE, dest as i64 * 8);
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
        self.asm.put(a::shift_imm(Shift::Lsr, X, X2, X0, 47));
        self.asm.imm(X16, INT_HI);
        self.asm.put(a::cmp(X, X2, X16, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Lo, float);
        self.asm.b_cond(Cond::Ne, slow);
        self.asm.put(a::shift_imm(Shift::Lsl, X, X3, X0, 17));
        self.asm.put(a::neg(X, true, X3, X3, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Vs, slow);
        self.asm.put(a::shift_imm(Shift::Lsr, X, X3, X3, 17));
        self.asm
            .put(a::logical_reg(Logic::Orr, X, X3, X3, X16, Shift::Lsl, 47));
        self.asm.b(Target::Label(store));
        self.asm.bind(float);
        self.asm.put(a::fmov_from_gpr(D0, X0));
        self.asm.put(Ok(a::fp1(a::Fp1::Fneg, D0, D0)));
        self.asm.put(a::fmov_to_gpr(X3, D0));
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
        self.asm.put(a::shift_imm(Shift::Lsr, X, X2, X0, 47));
        self.asm
            .put(a::logical_imm(Logic::And, X, X3, X0, Value::PAYLOAD_MASK));
        self.asm.imm(X16, TUPLE_HI);
        self.asm.put(a::cmp(X, X2, X16, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Ne, list);
        self.asm.ldr(X4, X3, TUPLE_LEN);
        self.asm.put(a::cmp_imm(X, X4, count as u32, false));
        self.asm.b_cond(Cond::Ne, slow);
        self.asm.add_const(X5, X3, TUPLE_ITEMS);
        self.asm.b(Target::Label(copy));
        self.asm.bind(list);
        self.asm.imm(X16, LIST_HI);
        self.asm.put(a::cmp(X, X2, X16, Shift::Lsl, 0));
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

    /// `NOT`: `R[A] = not R[D]` for the values [`Self::truth`] decides.
    fn not(&mut self, pc: usize, len: usize, ins: Ins) -> bool {
        if ins.a() * 8 > MAX_SLOT_BYTES {
            return false;
        }
        let slow = self.slow(pc, len);
        let (truthy, falsy, store) = (self.asm.label(), self.asm.label(), self.asm.label());
        if !self.load(X0, Operand::R(ins.d())) {
            return false;
        }
        self.truth(truthy, falsy, slow);
        self.asm.bind(truthy);
        self.asm.imm(X3, FALSE);
        self.asm.b(Target::Label(store));
        self.asm.bind(falsy);
        self.asm.imm(X3, TRUE);
        self.asm.bind(store);
        self.asm.str(X3, BASE, ins.a() as i64 * 8);
        true
    }

    /// Leaves in `x7` the items and in `x6` the length of the exact list (or, with `tuples`,
    /// tuple) in `x0`, and in `x3` the in-range position the immediate int in `x1` selects
    /// (a negative index counts from the end once); else `slow`.
    fn sequence_index(&mut self, tuples: bool, slow: Label) {
        let (found, tuple) = (self.asm.label(), self.asm.label());
        self.asm.put(a::shift_imm(Shift::Lsr, X, X2, X1, 47));
        self.asm.imm(X16, INT_HI);
        self.asm.put(a::cmp(X, X2, X16, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Ne, slow);
        self.asm.put(a::shift_imm(Shift::Lsl, X, X3, X1, 17));
        self.asm.put(a::shift_imm(Shift::Asr, X, X3, X3, 17));
        self.asm.put(a::shift_imm(Shift::Lsr, X, X4, X0, 47));
        self.asm
            .put(a::logical_imm(Logic::And, X, X5, X0, Value::PAYLOAD_MASK));
        self.asm.imm(X16, LIST_HI);
        self.asm.put(a::cmp(X, X4, X16, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Ne, if tuples { tuple } else { slow });
        self.asm.ldr(X6, X5, LIST_LEN);
        self.asm.ldr(X7, X5, LIST_ITEMS);
        self.asm.b(Target::Label(found));
        self.asm.bind(tuple);
        if tuples {
            self.asm.imm(X16, TUPLE_HI);
            self.asm.put(a::cmp(X, X4, X16, Shift::Lsl, 0));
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
        let slow = self.slow(pc, len);
        if !self.load(X0, Operand::R(ins.b())) || !self.load(X1, key) {
            return false;
        }
        self.sequence_index(true, slow);
        self.asm.put(a::ldst(
            IntMem::LdrX,
            X8,
            Addr::Index(X7, X3, IndexExt::Lsl, true),
        ));
        self.asm.str(X8, BASE, ins.a() as i64 * 8);
        true
    }

    /// Branch to the interpreter's precise writer only when this store needs its barrier.
    fn guard_element_store(&mut self, owner: Gpr, value: Gpr, slow: Label) {
        let store = self.asm.label();
        self.asm.mem(IntMem::Ldrb, X9, owner, HDR_GC);
        self.asm.tbz(false, X9, 0, store);
        self.asm.imm(X16, Value::HEAP_MIN);
        self.asm.put(a::cmp(X, value, X16, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Hs, slow);
        self.asm.bind(store);
    }

    /// `SET_ITEM` (and `SET_ITEM_LIST_INT`): `R[B][R[C]] = R[A]` into an exact, unsorted
    /// list at an in-range immediate index, when the write is a leaf.
    fn set_item(&mut self, pc: usize, len: usize, ins: Ins) -> bool {
        if ins.a() * 8 > MAX_SLOT_BYTES || len != 2 {
            return false;
        }
        let slow = self.slow(pc, len);
        if !self.load(X0, Operand::R(ins.b())) || !self.load(X1, Operand::R(ins.c())) {
            return false;
        }
        self.sequence_index(false, slow);
        self.asm.mem(IntMem::Ldrb, X9, X5, LIST_SORTING);
        self.asm.cbz(true, W, X9, slow);
        self.asm.ldr(X10, BASE, ins.a() as i64 * 8);
        self.guard_element_store(X5, X10, slow);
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
        self.asm.put(a::shift_imm(Shift::Lsr, X, X1, X0, 47));
        self.asm.imm(X16, HEAP_HI);
        self.asm.put(a::cmp(X, X1, X16, Shift::Lsl, 0));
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
        self.asm.put(a::shift_imm(Shift::Lsr, X, X2, X0, 47));
        self.asm.imm(X16, LIST_HI);
        self.asm.put(a::cmp(X, X2, X16, Shift::Lsl, 0));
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
        self.guard_element_store(X3, X7, slow);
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
        self.call_published(pc, len, helper as usize, X7, dest);
        self.asm.b(Target::Label(done));
        self.asm.section = section;
    }

    /// Calls the C helper at `helper` with (TH, `x0`, `second`) and the instruction at `pc`
    /// published as the interpreter's `slow!` publishes it: `ERR` leaves with `EXIT_RAISE` at
    /// the instruction; the result goes to `R[dest]`, if given; then a call that switched the
    /// tier off continues in the interpreter after the instruction.
    fn call_published(
        &mut self,
        pc: usize,
        len: usize,
        helper: usize,
        second: Gpr,
        dest: Option<usize>,
    ) {
        self.asm.add_const(X17, KBASE, self.delta(pc));
        self.asm.put(a::ldst_pair(
            PairOp::StpX,
            X17,
            BASE,
            PairAddr::Offset(TH, TH_PC),
        ));
        self.asm.mov(X2, second);
        self.asm.mov(X1, X0);
        self.asm.mov(X0, TH);
        self.asm.imm(X16, helper as u64);
        self.asm.put(a::branch_reg(BranchReg::Blr, X16));
        let (raise, off) = (self.asm.label(), self.asm.label());
        self.asm.imm(X16, Value::ERR.to_bits());
        self.asm.put(a::cmp(X, X0, X16, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Eq, raise);
        if let Some(dest) = dest {
            self.asm.str(X0, BASE, dest as i64 * 8);
        }
        self.asm.ldr(X17, Gpr::FP, F_ALLOWED);
        self.asm.mem(IntMem::Ldrb, X17, X17, 0);
        self.asm.cbz(false, W, X17, off);
        // Already out of line (a slow path): the exits below follow in the same section, so
        // the call's continuation jumps over them.
        let cont = self.asm.label();
        let cold = self.asm.section == Section::Cold;
        if cold {
            self.asm.b(Target::Label(cont));
        }
        let section = core::mem::replace(&mut self.asm.section, Section::Cold);
        self.asm.bind(raise);
        self.asm.imm(X0, vm::jit_api::EXIT_RAISE);
        self.asm.b(Target::Label(self.to_word));
        self.asm.bind(off);
        self.asm.add_const(X0, KBASE, self.delta(pc + len));
        self.asm.b(Target::Label(self.to_continue));
        self.asm.section = section;
        if cold {
            self.asm.bind(cont);
        }
    }

    /// `GET_ITER` of an exact list, tuple, str or dict or a `range`: [`get_iter`] (the
    /// interpreter's generic path for builtin iterables) with the instruction published;
    /// anything else takes the generic step.
    fn get_iter(&mut self, pc: usize, len: usize, ins: Ins) -> bool {
        let (dest, source) = (ins.a(), ins.d());
        if len != 2 || dest * 8 > MAX_SLOT_BYTES || source * 8 > MAX_SLOT_BYTES {
            return false;
        }
        let slow = self.slow(pc, len);
        let call = self.asm.label();
        self.asm.ldr(X0, BASE, source as i64 * 8);
        self.asm.put(a::shift_imm(Shift::Lsr, X, X2, X0, 47));
        for tag in [LIST_HI, TUPLE_HI, STR_HI, DICT_HI] {
            self.asm.imm(X16, tag);
            self.asm.put(a::cmp(X, X2, X16, Shift::Lsl, 0));
            self.asm.b_cond(Cond::Eq, call);
        }
        self.asm.imm(X16, HEAP_HI);
        self.asm.put(a::cmp(X, X2, X16, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Lo, slow);
        self.asm
            .put(a::logical_imm(Logic::And, X, X3, X0, Value::PAYLOAD_MASK));
        self.asm.ldr(X4, X3, HDR_TY);
        self.asm.imm(X16, self.input.range as u64);
        self.asm.put(a::cmp(X, X4, X16, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Ne, slow);
        self.asm.bind(call);
        let helper: unsafe extern "C" fn(*mut Thread, Value) -> u64 = get_iter;
        self.call_published(pc, len, helper as usize, X0, Some(dest));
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
        self.asm.ldr(X3, X1, RANGE_CURRENT);
        self.asm.ldr(X4, X1, RANGE_STEP);
        self.asm.ldr(X5, X1, RANGE_REMAINING);
        self.asm.put(a::shift_imm(Shift::Lsr, X, X6, X3, 47));
        self.asm.put(a::shift_imm(Shift::Lsr, X, X7, X4, 47));
        self.asm.imm(X16, INT_HI);
        self.asm.put(a::cmp(X, X6, X16, Shift::Lsl, 0));
        self.asm
            .put(a::ccmp(false, X, X7, CcmpOperand::Reg(X16), 0, Cond::Eq));
        self.asm.b_cond(Cond::Ne, slow);
        self.asm.put(a::shift_imm(Shift::Lsr, X, X6, X5, 47));
        self.asm.put(a::cmp(X, X6, X16, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Ne, slow);
        // The remaining count, shifted to the top: negative takes the generic step, zero is
        // exhaustion (nothing changes).
        self.asm.put(a::shift_imm(Shift::Lsl, X, X6, X5, 17));
        self.asm.tbz(true, X6, 63, slow);
        self.asm.cbz(false, X, X6, next);
        self.asm.put(a::shift_imm(Shift::Lsl, X, X7, X3, 17));
        self.asm.put(a::shift_imm(Shift::Lsl, X, X8, X4, 17));
        self.asm
            .put(a::add_shifted(AddSub::Adds, X, X7, X7, X8, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Vs, slow);
        self.asm.put(a::shift_imm(Shift::Lsr, X, X7, X7, 17));
        self.asm
            .put(a::logical_reg(Logic::Orr, X, X7, X7, X16, Shift::Lsl, 47));
        self.asm.str(X7, X1, RANGE_CURRENT);
        // A positive immediate count minus one never borrows into the tag.
        self.asm.put(a::add_imm(AddSub::Sub, X, X5, X5, 1, false));
        self.asm.str(X5, X1, RANGE_REMAINING);
        self.asm.str(X3, BASE, dest);
        self.asm.b(Target::Label(taken));
        true
    }

    /// Branches to `slow` unless the value at `[function + field]` is an exact dict whose
    /// keys version is `version`.
    fn dict_version(&mut self, function: Gpr, field: i64, version: u32, slow: Label) {
        self.asm.ldr(X2, function, field);
        self.asm.put(a::shift_imm(Shift::Lsr, X, X4, X2, 47));
        self.asm.imm(X16, DICT_HI);
        self.asm.put(a::cmp(X, X4, X16, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Ne, slow);
        self.asm
            .put(a::logical_imm(Logic::And, X, X2, X2, Value::PAYLOAD_MASK));
        self.asm.mem(IntMem::LdrW, X4, X2, DICT_KEYS_VERSION);
        self.asm.imm(X16, u64::from(version));
        self.asm.put(a::cmp(W, X4, X16, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Ne, slow);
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
        let aux = site.aux;
        let append = aux & vm::jit_api::AUX_LIST_APPEND != 0;
        if append && count != 1 {
            return false;
        }
        let site = core::ptr::from_ref(site).addr() as u64;
        let slow = self.slow(pc, len);
        self.asm.imm(X9, site);
        self.asm.ldr(X10, X9, SITE_CACHED);
        self.asm.ldr(X11, BASE, (window as i64 - 2) * 8);
        self.asm.put(a::cmp(X, X10, X11, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Ne, slow);
        self.asm.mem(IntMem::LdrW, X12, X9, SITE_AUX);
        self.asm.imm(X16, u64::from(aux));
        self.asm.put(a::cmp(W, X12, X16, Shift::Lsl, 0));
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
            self.asm.imm(X16, u64::from(vm::quicken::POISON));
            self.asm.put(a::cmp(W, X12, X16, Shift::Lsl, 0));
            self.asm.b_cond(Cond::Eq, slow);
        } else {
            if !self.heap_version(window, slow) {
                return false;
            }
            self.asm.mem(IntMem::LdrW, X12, X9, SITE_VERSION);
            self.asm.put(a::cmp(W, X4, X12, Shift::Lsl, 0));
            self.asm.b_cond(Cond::Ne, slow);
        }
        self.asm.add_const(X17, KBASE, self.delta(pc));
        self.asm.put(a::ldst_pair(
            PairOp::StpX,
            X17,
            BASE,
            PairAddr::Offset(TH, TH_PC),
        ));
        self.asm.mov(X0, TH);
        self.asm.mov(X1, X11);
        // A `NoSelf` window's arguments start after the empty receiver slot.
        if no_self {
            self.asm.add_const(X2, BASE, (window as i64 + 1) * 8);
            self.asm.imm(X3, count as u64);
        } else {
            self.asm.add_const(X2, BASE, window as i64 * 8);
            self.asm.imm(X3, (count + 1) as u64);
        }
        let native: unsafe extern "C" fn(*mut Thread, Value, *const Value, usize) -> u64 =
            vm::jit_api::native_method_cached;
        self.asm.imm(X16, (native as usize) as u64);
        self.asm.put(a::branch_reg(BranchReg::Blr, X16));
        let raise = self.asm.label();
        self.asm.imm(X16, Value::ERR.to_bits());
        self.asm.put(a::cmp(X, X0, X16, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Eq, raise);
        self.asm.str(X0, BASE, dest as i64 * 8);
        let off = self.asm.label();
        self.asm.ldr(X17, Gpr::FP, F_ALLOWED);
        self.asm.mem(IntMem::Ldrb, X17, X17, 0);
        self.asm.cbz(false, W, X17, off);
        let section = core::mem::replace(&mut self.asm.section, Section::Cold);
        self.asm.bind(raise);
        self.asm.imm(X0, vm::jit_api::EXIT_RAISE);
        self.asm.b(Target::Label(self.to_word));
        self.asm.bind(off);
        self.asm.add_const(X0, KBASE, self.delta(pc + len));
        self.asm.b(Target::Label(self.to_continue));
        self.asm.section = section;
        true
    }

    /// `CALL`/`CALL_METHOD` (and their `PY_EXACT` forms) of an exact Python function taking
    /// exactly the window's values: the frame push of `enter_exact`, then the callee's
    /// entry. A method window with `NoSelf` builds the frame one slot higher (F6). A bound
    /// `method` of such a function gets its receiver prepended: shifted into a plain window,
    /// written into the free `NoSelf` slot of a method window. Other callees and
    /// recursion-limit hits take the generic step.
    fn call(&mut self, pc: usize, len: usize, ins: Ins, method: bool) -> bool {
        let (window, count) = (ins.b(), ins.c());
        let fits = (window + count + 2) * 8 <= MAX_SLOT_BYTES && count + 2 <= 4095;
        if window < 2 || !fits || len != 2 {
            return false;
        }
        let slow = self.slow(pc, len);
        let bound = self.asm.label();
        if method {
            let no_self = self.asm.label();
            self.asm.ldr(X1, BASE, window as i64 * 8);
            self.asm.imm(X16, NO_SELF);
            self.asm.put(a::cmp(X, X1, X16, Shift::Lsl, 0));
            self.asm.b_cond(Cond::Eq, no_self);
            self.push_frame(pc, len, ins, window, count + 1, slow, slow);
            self.asm.bind(no_self);
            self.push_frame(pc, len, ins, window + 1, count, slow, bound);
            self.asm.bind(bound);
            self.push_bound(pc, len, ins, count, slow, false);
        } else {
            self.push_frame(pc, len, ins, window, count, slow, bound);
            self.asm.bind(bound);
            self.push_bound(pc, len, ins, count, slow, true);
        }
        true
    }

    /// The frame push of a call whose callee is in `R[B-2]` and whose `nargs` arguments start
    /// at `R[window]`, then the callee's entry; `bound` when the callee is no exact Python
    /// function (`x0` = the callee, `x1` = its tag), `slow` unless it has that fast arity and
    /// the recursion limit allows it.
    fn push_frame(
        &mut self,
        pc: usize,
        len: usize,
        ins: Ins,
        window: usize,
        nargs: usize,
        slow: Label,
        bound: Label,
    ) {
        self.asm.ldr(X0, BASE, (ins.b() as i64 - 2) * 8);
        self.asm.put(a::shift_imm(Shift::Lsr, X, X1, X0, 47));
        self.asm.imm(X16, FUNC_HI);
        self.asm.put(a::cmp(X, X1, X16, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Ne, bound);
        self.enter_frame(pc, len, ins, window, nargs, slow, None);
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
        self.asm.imm(X16, HEAP_HI);
        self.asm.put(a::cmp(X, X1, X16, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Lo, slow);
        self.asm
            .put(a::logical_imm(Logic::And, X, X2, X0, Value::PAYLOAD_MASK));
        self.asm.mem(IntMem::Ldrb, X3, X2, HDR_KIND);
        self.asm
            .put(a::cmp_imm(W, X3, ObjKind::BoundMethod as u32, false));
        self.asm.b_cond(Cond::Ne, slow);
        self.asm.ldr(X9, X2, BoundMethod::RECEIVER_OFFSET as i64);
        self.asm.ldr(X0, X2, BoundMethod::FUNCTION_OFFSET as i64);
        self.asm.put(a::shift_imm(Shift::Lsr, X, X1, X0, 47));
        self.asm.imm(X16, FUNC_HI);
        self.asm.put(a::cmp(X, X1, X16, Shift::Lsl, 0));
        self.asm.b_cond(Cond::Ne, slow);
        self.enter_frame(pc, len, ins, ins.b(), given + 1, slow, Some(shift));
    }

    /// The common frame push (`x0` = the exact function): the arity guard, the stack room a
    /// receiver shift writes into, the depth; then the receiver in `x9` (`receiver`: shifted
    /// in or into the slot), the header and the callee's entry.
    fn enter_frame(
        &mut self,
        pc: usize,
        len: usize,
        ins: Ins,
        window: usize,
        nargs: usize,
        slow: Label,
        receiver: Option<bool>,
    ) {
        self.asm
            .put(a::logical_imm(Logic::And, X, X2, X0, Value::PAYLOAD_MASK));
        self.asm.mem(IntMem::Ldrh, X3, X2, FUNC_ARITY);
        self.asm.put(a::cmp_imm(W, X3, nargs as u32, false));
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
        self.asm.str(BASE, X6, CALLER_BASE);
        self.asm.add_const(X7, KBASE, self.delta(pc + len));
        self.asm.str(X7, X6, RET);
        self.asm.str(X0, X6, FUNC);
        let info = FrameInfo::new(ins.a() as u16, 0, nargs as u32)
            .to_value()
            .to_bits();
        self.asm.imm(X8, info);
        self.asm.str(X8, X6, INFO);
        self.asm.mov(BASE, X6);
        // The callee's machine code from its `ENTER` when it has some and the tier is still
        // allowed, else the interpreter at its word 0.
        self.asm.ldr(X0, X2, FUNC_ENTRY);
        self.asm.ldr(KBASE, X2, FUNC_KBASE);
        let interpret = self.to_continue;
        self.asm.ldr(X17, Gpr::FP, F_ALLOWED);
        self.asm.mem(IntMem::Ldrb, X17, X17, 0);
        self.asm.cbz(false, W, X17, interpret);
        self.asm.ldr(X16, KBASE, K_BASELINE);
        self.asm.cbz(false, X, X16, interpret);
        self.asm.ldr(X16, X16, record_offsets::ENTRY as i64);
        self.asm.put(a::branch_reg(BranchReg::Br, X16));
    }
}

/// What an attribute plan does after its type-version guard matched.
#[derive(Clone, Copy, Debug)]
enum Hit {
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
    fn of_entry(entry: &PolyEntry) -> Option<Self> {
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
    const fn constant(bits: u64, index: u32) -> Self {
        if index == NO_DICT_FIELD {
            Self::Constant(bits)
        } else {
            Self::Unshadowed(bits, index)
        }
    }
}

/// Whether `op` is a canonical form that quickening specialises (its sites count toward
/// recompilation while they run as generic steps).
fn quickens(op: Op) -> bool {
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
const fn versioned(version: u32) -> bool {
    version != 0 && version != vm::quicken::POISON
}

/// A binary operation with a template.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Arith {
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
enum Form {
    /// `R[B] op R[C]`.
    Vv,
    /// `R[B] op K[C]`.
    Vk,
    /// `K[C] op R[B]`.
    Kv,
}

impl Arith {
    /// Whether the template handles ints only (others mix ints and floats).
    const fn int_only(self) -> bool {
        !matches!(self, Self::Add | Self::Sub | Self::Mul | Self::TrueDiv)
    }

    /// The operation and shape of `op`, when it has a template.
    const fn of(op: Op) -> Option<(Self, Form)> {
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
enum Operand {
    /// `R[index]`.
    R(usize),
    /// `K[index]`.
    K(usize),
}
