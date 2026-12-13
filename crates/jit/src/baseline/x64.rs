//! The x86-64 templates and runtime stubs of the baseline tier (docs/design/baseline-tier.md
//! §4, §5; docs/adr/0083-baseline-template-tier.md "x86-64"). The same template set as
//! `arm64.rs`, hand-written for the System V ABI.
//!
//! Registers: the tier's [`Shared`] block `rbx`, BASE `r13`, KBASE `r14`, TH `r15` (all
//! callee-saved in System V, so they survive the C helpers). The threaded handlers'
//! `rust-preserve-none` registers are `pc` r12, BASE r13, KBASE r14, the dispatch table r15,
//! `th` rdi and `ins` rsi: a generic step and an exit move TH and the table into place. The
//! dispatch table (0 inside the trampoline), quick-step table and shared interpreter pointer
//! live in the activation frame at `[rsp]`, which every template addresses (templates never move `rsp`;
//! `call`s keep it 16-byte aligned). Every other register (`rax`, `rcx`, `rdx`, `rsi`, `rdi`,
//! `r8`–`r12`) is a scratch register of one template; `r11` loads immediates.
//!
//! A function's code starts with five veneers (`jmp transfer`, `jmp exit_continue`,
//! `jmp leave`, `jmp exit_word` and the exited check), so no instruction starts at offset 0
//! (a zero map entry means "no instruction"). Then come the instructions in bytecode order,
//! then their slow paths. Branches to labels take `rel8` where a first assembly of the same
//! layout found them in range, else `rel32`; runtime-stub branches are `rel32`.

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
use isa::x64::{
    Alu, Cond, CpuFeatures, Emitter, Ext, Gpr, Mem, RegMem, Round, Scale, Shift, SseOp, Width, Xmm, forms,
};
use objects::{Gc, SigArg, SigEffects, SigRet};

use crate::helpers::typed::int_range;

/// This host has a baseline backend.
pub const SUPPORTED: bool = true;

const RAX: Gpr = Gpr::RAX;
const RCX: Gpr = Gpr::RCX;
const RDX: Gpr = Gpr::RDX;
const RSI: Gpr = Gpr::RSI;
const RDI: Gpr = Gpr::RDI;
const R8: Gpr = Gpr::R8;
const R9: Gpr = Gpr::R9;
const R10: Gpr = Gpr::R10;
/// The immediate scratch register.
const R11: Gpr = Gpr::R11;
const R12: Gpr = Gpr::R12;
const RSP: Gpr = Gpr::RSP;
/// The tier's [`Shared`] block.
const SHARED: Gpr = Gpr::RBX;
/// `BASE`.
const BASE: Gpr = Gpr::R13;
/// `KBASE`.
const KBASE: Gpr = Gpr::R14;
/// The running thread.
const TH: Gpr = Gpr::R15;
/// The handler's `pc` register.
const HPC: Gpr = Gpr::R12;
/// The handler's dispatch-table register.
const HTABLE: Gpr = Gpr::R15;
/// The handler's `th` register.
const HTH: Gpr = Gpr::RDI;
/// The handler's `ins` register.
const HINS: Gpr = Gpr::RSI;

const XMM0: Xmm = Xmm::XMM0;
const XMM1: Xmm = Xmm::XMM1;

const X: Width = Width::W64;
const W: Width = Width::W32;

/// The largest slot offset a template addresses (the arm64 backend's limit, so both
/// backends compile the same instructions as templates).
const MAX_SLOT_BYTES: usize = 4095 * 8;
/// The immediate int tag in place (`INT_HI << 47`).
const INT_TAG: u64 = INT_HI << 47;

const _: () = assert!(size_of::<Entry>() == 8, "dispatch entries are one word");
const _: () = assert!(
    SHARED_RUNNING == 0,
    "slots find the shared block through `running`"
);

/// Bytes of an activation's native frame at `rsp` (below the return address of the direct
/// entry's driver or the trampoline's saved registers): the words a generic step reloads
/// after the stepping handler (which preserves only `rsp`). 8 mod 16, so `rsp` is 16-byte
/// aligned inside an activation.
pub const ACTIVATION: i32 = 72;
/// Activation-frame slot of the shared block.
const F_SHARED: i64 = 0;
/// Activation-frame slot of the thread's dispatch table (0 in trampoline activations).
pub const F_TABLE: i64 = 8;
/// Activation-frame slot of TH.
const F_TH: i64 = 16;
/// Activation-frame slot of the quick-step table.
const F_QUICK: i64 = 24;
/// Activation-frame slot of the interpreter link.
const F_INTERP: i64 = 32;
/// Activation-frame slot where a generic step keeps BASE.
const F_BASE: i64 = 40;
/// Activation-frame slot where a generic step keeps KBASE.
const F_KBASE: i64 = 48;
/// Activation-frame slot where the transfer keeps the pc of a function-entry trace it enters.
const F_PC: i64 = 56;

/// The callee-saved registers the trampoline saves (an even count keeps the activation
/// aligned as in a direct entry).
pub const SAVED: [Gpr; 6] = [Gpr::RBP, Gpr::RBX, Gpr::R12, Gpr::R13, Gpr::R14, Gpr::R15];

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
    /// An entry of the constant pool after the code (`[rip + disp32]`).
    Pool(usize),
}

/// A forward assembler with two sections and labels. [`Emitter`] encodes the instructions;
/// this layer owns layout, branch relaxation and pool relocations.
#[derive(Debug)]
struct Asm {
    hot: Vec<u8>,
    cold: Vec<u8>,
    section: Section,
    labels: Vec<Option<(Section, usize)>>,
    /// Branch displacement fields: their section, byte offset and width (1 or 4), and what
    /// they reach.
    fixups: Vec<(Section, usize, usize, Target)>,
    /// Per branch to a label, in emission order: whether it takes the 2-byte `rel8` form
    /// (a previous pass of the same compilation found it in range, [`Asm::finish`]).
    short: Vec<bool>,
    /// Branches to labels emitted so far.
    branches: usize,
    /// The 64-bit constants `[rip]` operands read, placed after the code.
    pool: Vec<u64>,
    ok: bool,
}

impl Asm {
    /// The two own-slot guards, as on arm64. Keep the helper arguments intact on a miss.
    fn js_dict_slot(&mut self, store: bool, shared_load: bool, probe: Label) {
        let (versioned, access) = (self.label(), self.label());
        self.tag(R9, RDX);
        self.cmpi(R9, DICT_HI);
        self.jcc(Cond::Ne, probe);
        self.payload(R9, RDX);
        if shared_load {
            let private = self.label();
            self.js_shared_load(private, None);
            self.bind(private);
        }
        self.ldh(RAX, R9, DICT_SHAPE);
        self.alui(Alu::And, RAX, STRING_SHAPE_MASK as i32);
        self.jcc(Cond::E, versioned);
        self.cmpm_w(RAX, RSI, JS_SLOT_SHAPE);
        self.jcc(Cond::Ne, probe);
        self.js_values_base(R10, RAX, EXTERNAL_VALUES);
        self.ld32(RAX, RSI, JS_SLOT_INDEX);
        let at = self.mi(R10, RAX, Scale::S8, 0);
        self.e(|e| e.lea(X, R10, at));
        self.jmp(access);
        self.bind(versioned);
        self.ld32(RAX, RSI, JS_SLOT_VERSION);
        self.test(RAX);
        self.jcc(Cond::E, probe);
        self.cmpm_w(RAX, R9, DICT_KEYS_VERSION);
        self.jcc(Cond::Ne, probe);
        self.ld(R10, RSI, JS_SLOT_PTR);
        if store {
            self.ld32(RAX, RSI, JS_SLOT_ENTRY);
        }
        self.bind(access);
        if store {
            self.guard_indexed_store(R9, RCX, RAX, R8, probe);
            self.tag(RAX, RCX);
            self.cmpi(RAX, HEAP_HI);
            self.jcc(Cond::E, probe);
            self.st(RCX, R10, 0);
        } else {
            self.ld(RAX, R10, 0);
        }
    }

    fn js_values_base(&mut self, dst: Gpr, layout: Gpr, flag: u32) {
        let (inline, ready) = (self.label(), self.label());
        self.e(|e| e.test_ri(W, layout, flag as i32));
        self.jcc(Cond::E, inline);
        self.ld(dst, R9, DICT_VALUES);
        self.jmp(ready);
        self.bind(inline);
        self.lea(dst, R9, DICT_VALUES);
        self.bind(ready);
    }

    /// Match the live interpreter first way; a plain-table hint must validate both
    /// the physical entry bound and the key, even when its table certificate matches.
    fn js_shared_load(&mut self, miss: Label, hit: Option<Label>) {
        let (plain, embedded, compact) = (self.label(), self.label(), self.label());
        self.ld(R8, RSI, JS_SLOT_IC);
        self.ldh(RAX, R8, ATTR_COUNTER);
        self.cmpi32(RAX, u32::from(vm::quicken::SPECIALISED));
        self.jcc(Cond::Ne, miss);
        self.ld32(RAX, R8, ATTR_GUARD);
        self.test(RAX);
        self.jcc(Cond::E, miss);
        self.ldh(R11, R9, DICT_SHAPE);
        self.ld32(R10, R8, ATTR_INDEX);
        self.cmpi32(RAX, JS_PLAIN_TABLE);
        self.jcc(Cond::E, plain);
        self.alui(Alu::And, R11, STRING_SHAPE_MASK as i32);
        self.alu(Alu::Cmp, R11, RAX);
        self.jcc(Cond::Ne, miss);
        self.js_values_base(R11, R11, EXTERNAL_VALUES);
        let at = self.mi(R11, R10, Scale::S8, 0);
        self.e(|e| e.mov_rm(X, RAX, at));
        if let Some(hit) = hit { self.jmp(hit); } else { self.e(|e| e.ret()); }
        self.bind(plain);
        self.cmpi32(R11, JS_PLAIN_TABLE);
        self.jcc(Cond::Ne, miss);
        self.ldb(RCX, R9, DICT_MODE);
        self.lea(R11, R9, TABLE_BASE);
        self.e(|e| e.test_ri(W, RCX, i32::from(objects::dict::MODE_DETACHED)));
        self.jcc(Cond::E, embedded);
        self.ld(R11, R11, 0);
        self.test(R11);
        self.jcc(Cond::E, miss);
        self.bind(embedded);
        self.cmpm(R10, R11, TABLE_ENTRIES_LEN);
        self.jcc(Cond::Ae, miss);
        self.ld(R11, R11, TABLE_ENTRIES);
        self.mov(RAX, R10);
        self.shift(Shift::Shl, RAX, 4);
        self.alu(Alu::Add, R11, RAX);
        self.e(|e| e.test_ri(W, RCX, i32::from(objects::dict::MODE_GENERAL)));
        self.jcc(Cond::E, compact);
        let at = self.mi(R11, R10, Scale::S8, 8);
        self.e(|e| e.lea(X, R11, at));
        self.bind(compact);
        self.ld(RAX, R8, ATTR_NAME);
        self.cmpm(RAX, R11, 0);
        self.jcc(Cond::Ne, miss);
        self.ld(RAX, R11, 8);
        if let Some(hit) = hit { self.jmp(hit); } else { self.e(|e| e.ret()); }
    }

    /// Only an exact compiled function has a method-window convention fixed by these
    /// flags. Other callables take the runtime path, without staging a receiver first.
    fn js_method_window(&mut self, miss: Label) {
        let (native, store, bound) = (self.label(), self.label(), self.label());
        self.tag(R9, RAX);
        self.cmpi(R9, FUNC_HI);
        self.jcc(Cond::Ne, native);
        self.payload(R9, RAX);
        self.ld(R9, R9, FUNC_CODE);
        self.testm32(R9, vm::code::Code::FLAGS_OFFSET as i64, (compiler::CodeFlags::METHOD | compiler::CodeFlags::JS_THIS).bits());
        self.jmp(store);
        // A native function takes the receiver when its definition says so; one without a
        // definition takes the runtime path.
        self.bind(native);
        self.cmpi(R9, HEAP_HI);
        self.jcc(Cond::Ne, miss);
        self.payload(R9, RAX);
        self.ldb(R8, R9, HDR_KIND);
        self.cmpi32(R8, ObjKind::NativeFunction as u32);
        self.jcc(Cond::Ne, miss);
        self.ld(R9, R9, NATIVE_DEF);
        self.test(R9);
        self.jcc(Cond::E, miss);
        self.ldb(R8, R9, DEF_JS_RECEIVER);
        self.test(R8);
        self.bind(store);
        self.mov(R9, RDX);
        self.jcc(Cond::Ne, bound);
        self.imm(R9, NO_SELF);
        self.bind(bound);
        self.st(R9, RCX, 0);
    }

    /// First-bucket own string-key identity probe in an embedded ordinary dictionary.
    fn js_hash_read(&mut self, prop: bool, miss: Label) {
        self.tag(RAX, RDX);
        self.cmpi(RAX, DICT_HI);
        self.jcc(Cond::Ne, miss);
        self.payload(R9, RDX);
        self.ldb(RAX, R9, DICT_MODE);
        let flags = objects::dict::MODE_GENERAL | objects::dict::MODE_INLINE
            | objects::dict::MODE_DETACHED | objects::dict::MODE_METADATA;
        self.e(|e| e.test_ri(W, RAX, i32::from(flags)));
        self.jcc(Cond::Ne, miss);
        self.cmpm32(R9, DICT_KEYS_VERSION, objects::dict::KEYS_UNCACHEABLE);
        self.jcc(Cond::E, miss);
        if prop {
            self.ld(R8, RSI, JS_SLOT_IC);
            self.ld(R8, R8, ATTR_NAME);
        } else {
            self.tag(RAX, RCX);
            self.cmpi(RAX, STR_HI);
            self.jcc(Cond::Ne, miss);
            self.mov(R8, RCX);
        }
        self.payload(RAX, R8);
        self.ld(RAX, RAX, STR_HASH);
        self.alui(Alu::Cmp, RAX, -1);
        self.jcc(Cond::E, miss);
        self.ld(R10, R9, DICT_SLOTS);
        self.alui(Alu::Sub, R10, 1);
        self.cmpi(R10, DICT_BYTE_SLOTS - 1);
        self.jcc(Cond::A, miss);
        self.alu(Alu::And, RAX, R10);
        self.ld(R10, R9, DICT_INDICES);
        let bucket = self.mi(R10, RAX, Scale::S1, 0);
        self.e(|e| e.movzx_rm(W, RAX, Ext::Byte, bucket));
        self.cmpi32(RAX, DICT_BYTE_SENTINEL);
        self.jcc(Cond::Ae, miss);
        self.ld(R10, R9, DICT_ENTRIES);
        self.shift(Shift::Shl, RAX, 4);
        self.alu(Alu::Add, R10, RAX);
        self.cmpm(R8, R10, 0);
        self.jcc(Cond::Ne, miss);
        self.ld(RAX, R10, 8);
    }

    /// An exact Array with a dense prefix at an in-bounds immediate index.
    fn guard_js_array_index(&mut self, store: bool, probe: Label) {
        self.tag(RAX, RDX);
        self.cmpi(RAX, LIST_HI);
        self.jcc(Cond::Ne, probe);
        self.payload(R9, RDX);
        if store {
            self.cmpm32(R9, HDR_AUX, 0);
        } else {
            self.testm32(R9, HDR_AUX, LIST_JS_HOLES);
        }
        self.jcc(Cond::Ne, probe);
        self.index_payload(RAX, RCX);
        self.cmpm(RAX, R9, LIST_LEN);
        self.jcc(Cond::Ae, probe);
    }

    fn js_array_slot(&mut self, store: bool, probe: Label) {
        self.guard_js_array_index(store, probe);
        let at = self.mi(R10, RAX, Scale::S8, 0);
        if store {
            self.ldb(R11, R9, LIST_SORTING);
            self.test(R11);
            self.jcc(Cond::Ne, probe);
            self.guard_indexed_store(R9, R8, RAX, R10, probe);
            self.ld(R10, R9, LIST_ITEMS);
            self.e(|e| e.mov_mr(X, at, R8));
        } else {
            self.ld(R10, R9, LIST_ITEMS);
            self.e(|e| e.mov_rm(X, RAX, at));
        }
    }

    /// Fixed private typed view. Leave the stub's receiver/key/value (rdx/rcx/r8)
    /// intact on every miss; only the final store changes guest storage.
    fn js_typed_address(&mut self, hint: vm::jit_api::js_cache::TypedIndex, store: bool, miss: Label) -> Mem {
        use crate::ir::field::Field::*;
        use vm::js_runtime::buffers::{
            BackingCell, JsTypedArray, VIEW_LENGTH_TRACKING, VIEW_PENDING, VIEW_READONLY,
        };

        self.exact_payload(R9, RDX, HEAP_HI, miss);
        let family = self.m(R9, HDR_KIND);
        self.e(|e| e.alu_mi8(Alu::Cmp, family, ObjKind::Native as u8));
        self.jcc(Cond::Ne, miss);
        self.ld(RAX, R9, objects::native::Native::OPERATIONS_OFFSET as i64);
        self.cmpi(RAX, hint.operations as u64);
        self.jcc(Cond::Ne, miss);
        let kind = self.m(R9, JsTypedArray::KIND_OFFSET as i64);
        self.e(|e| e.alu_mi8(Alu::Cmp, kind, hint.kind as u8));
        self.jcc(Cond::Ne, miss);
        let flags = self.m(R9, i64::from(JsTaFlags.offset()));
        let disallowed = VIEW_LENGTH_TRACKING | VIEW_PENDING | if store { VIEW_READONLY } else { 0 };
        self.e(|e| e.test_mi8(flags, disallowed));
        self.jcc(Cond::Ne, miss);
        self.ld(R10, R9, i64::from(JsTaCell.offset()));
        let state = self.m(R10, BackingCell::STATE_OFFSET as i64);
        self.e(|e| e.alu_mi8(Alu::Cmp, state, BackingCell::PRIVATE_STATE));
        self.jcc(Cond::Ne, miss);
        self.ld(RAX, R9, i64::from(JsTaByteEnd.offset()));
        self.cmpm(RAX, R10, i64::from(BackingByteLen.offset()));
        self.jcc(Cond::A, miss);

        self.exact_payload(RAX, RCX, INT_HI, miss);
        self.cmpm(RAX, R9, i64::from(JsTaLength.offset()));
        self.jcc(Cond::Ae, miss);
        self.ld(R9, R9, i64::from(JsTaByteOffset.offset()));
        let data = self.m(R10, i64::from(BackingData.offset()));
        self.e(|e| e.alu_rm(Alu::Add, X, R9, data));
        let scale = match hint.kind.width() {
            1 => Scale::S1,
            2 => Scale::S2,
            4 => Scale::S4,
            8 => Scale::S8,
            _ => unreachable!("invalid element width"),
        };
        self.mi(R9, RAX, scale, 0)
    }

    /// `rd` = the payload of `value` when it is an immediate int: a nonnegative int is its
    /// index; a negative int (at least 2^46) and any other value (another tag, at least 2^47
    /// or wrapped below zero) are beyond every length, so an unsigned bounds check is also
    /// the tag check.
    fn index_payload(&mut self, rd: Gpr, value: Gpr) {
        self.mov(rd, value);
        self.pooled(INT_HI << 47, |e, mem| e.alu_rm(Alu::Sub, X, rd, mem));
    }

    /// The own entry of the string `key` in the exact dict `object` with a literal's inline
    /// keys, found by identity as `dict::get_identical`: every entry of a literal of at most
    /// `IDENTITY_SCAN` keys, else entry `hint`. An inline dict has no property metadata, so
    /// the entry is a plain data property. Leaves the dict in `r9` and the entry's value
    /// offset (8 times its index) in `rdi`; clobbers `rax`, `r10` and `r11`.
    fn js_literal_entry(&mut self, object: Gpr, key: Gpr, hint: u32, miss: Label) {
        use objects::dict::{IDENTITY_SCAN, MODE_DETACHED, MODE_INLINE};
        let (big, next, found) = (self.label(), self.label(), self.label());
        self.tag(RAX, object);
        self.cmpi(RAX, DICT_HI);
        self.jcc(Cond::Ne, miss);
        self.tag(RAX, key);
        self.cmpi(RAX, STR_HI);
        self.jcc(Cond::Ne, miss);
        self.payload(R9, object);
        self.ldb(RAX, R9, DICT_MODE);
        self.alui(Alu::And, RAX, i32::from(MODE_INLINE | MODE_DETACHED));
        self.cmpi32(RAX, u32::from(MODE_INLINE));
        self.jcc(Cond::Ne, miss);
        // The keys are the literal's frozen template's dense two-word entries.
        self.ld(RDI, R9, TABLE_BASE);
        self.payload(RDI, RDI);
        self.ld(R11, RDI, TABLE_BASE + TABLE_ENTRIES_LEN);
        self.ld(RDI, RDI, DICT_ENTRIES);
        self.mov(R10, RDI);
        self.cmpi(R11, IDENTITY_SCAN as u64);
        self.jcc(Cond::A, big);
        // `r11`: the end of the entries.
        self.shift(Shift::Shl, R11, 4);
        self.alu(Alu::Add, R11, RDI);
        self.alu(Alu::Cmp, RDI, R11);
        self.jcc(Cond::Ae, miss);
        self.bind(next);
        self.cmpm(key, RDI, 0);
        self.jcc(Cond::E, found);
        self.alui(Alu::Add, RDI, 16);
        self.alu(Alu::Cmp, RDI, R11);
        self.jcc(Cond::B, next);
        self.jmp(miss);
        self.bind(big);
        if let Some(index) = i32::try_from(hint).ok().filter(|&index| index <= 4095) {
            self.cmpi(R11, u64::from(hint));
            self.jcc(Cond::Be, miss);
            self.alui(Alu::Add, RDI, index * 16);
            self.cmpm(key, RDI, 0);
            self.jcc(Cond::E, found);
        }
        self.jmp(miss);
        self.bind(found);
        self.alu(Alu::Sub, RDI, R10);
        self.shift(Shift::Shr, RDI, 1);
    }

    /// The probe of `dict::find_fast` for the string `key` (`rcx`) with the cached hash `r8`
    /// in the compact, embedded string table of the dict `r9`, with a one-byte index: `found`
    /// at the identical key, `absent` at an empty bucket, `undecided` at a key of the same
    /// (or no cached) hash, which only a string comparison decides, and at any other table.
    /// Clobbers `rax`, `rsi`, `rdi` and `r9` to `r11`.
    fn js_str_probe(&mut self, found: Label, absent: Label, undecided: Label) {
        use objects::dict::{MODE_DETACHED, MODE_GENERAL, MODE_INLINE};
        let (probe, next) = (self.label(), self.label());
        self.ldb(R10, R9, DICT_MODE);
        self.e(|e| e.test_ri(W, R10, i32::from(MODE_GENERAL | MODE_INLINE | MODE_DETACHED)));
        self.jcc(Cond::Ne, undecided);
        self.ld(R11, R9, DICT_SLOTS);
        self.alui(Alu::Sub, R11, 1);
        self.cmpi(R11, DICT_BYTE_SLOTS - 1);
        self.jcc(Cond::A, undecided);
        self.ld(RDI, R9, DICT_INDICES);
        self.ld(R9, R9, DICT_ENTRIES);
        self.mov(RAX, R8);
        self.alu(Alu::And, RAX, R11);
        self.mov(RSI, R8);
        self.bind(probe);
        let bucket = self.mi(RDI, RAX, Scale::S1, 0);
        self.e(|e| e.movzx_rm(W, R10, Ext::Byte, bucket));
        self.cmpi32(R10, DICT_BYTE_SENTINEL);
        self.jcc(Cond::E, next);
        self.jcc(Cond::A, absent);
        self.shift(Shift::Shl, R10, 4);
        let key = self.mi(R9, R10, Scale::S1, 0);
        self.e(|e| e.mov_rm(X, R10, key));
        self.alu(Alu::Cmp, R10, RCX);
        self.jcc(Cond::E, found);
        self.shift(Shift::Shl, R10, 17);
        self.shift(Shift::Shr, R10, 17);
        self.ld(R10, R10, STR_HASH);
        self.alu(Alu::Cmp, R10, R8);
        self.jcc(Cond::E, undecided);
        self.cmpi(R10, u64::MAX);
        self.jcc(Cond::E, undecided);
        // `dict::Probe::advance`.
        self.bind(next);
        self.shift(Shift::Shr, RSI, 5);
        let step = self.mi(RAX, RAX, Scale::S4, 1);
        self.e(|e| e.lea(X, RAX, step));
        self.alu(Alu::Add, RAX, RSI);
        self.alu(Alu::And, RAX, R11);
        self.jmp(probe);
    }

    /// Branches to the interpreter's precise writer only when this store needs its barrier
    /// (clobbers `r11`).
    fn guard_element_store(&mut self, owner: Gpr, value: Gpr, slow: Label) {
        let store = self.label();
        self.ldb(R11, owner, HDR_GC);
        self.e(|e| e.test_ri(W, R11, 1));
        self.jcc(Cond::E, store);
        self.cmpi(value, Value::HEAP_MIN);
        self.jcc(Cond::Ae, slow);
        self.bind(store);
    }

    /// A dirty indexed slot is already covered even while its owner is watched.
    fn guard_indexed_store(&mut self, owner: Gpr, value: Gpr, index: Gpr, work: Gpr, slow: Label) {
        use gc::Heap;

        let store = self.label();
        let flags = self.m(owner, HDR_GC);
        self.e(|e| e.test_mi8(flags, 1));
        self.jcc(Cond::E, store);
        self.cmpi(value, Value::HEAP_MIN);
        self.jcc(Cond::B, store);
        self.cmpi(index, Heap::CARD_INDEX_LIMIT as u64);
        self.jcc(Cond::Ae, slow);
        self.ld(R11, SHARED, SHARED_CARD_CACHE);
        self.ld(R11, R11, 0);
        self.test(R11);
        self.jcc(Cond::E, slow);
        let sum = self.mi(index, owner, Scale::S8, 0);
        self.e(|e| e.lea(X, work, sum));
        self.shift(Shift::Shr, work, Heap::CARD_SHIFT as u8);
        self.alui(Alu::And, work, Heap::CARD_CACHE_MASK as i32);
        let tag = self.mi(R11, work, Scale::S8, 0);
        self.e(|e| e.mov_rm(X, R11, tag));
        self.mov(work, index);
        self.shift(Shift::Shr, work, Heap::CARD_SHIFT as u8);
        self.alu(Alu::Xor, R11, work);
        self.shift(Shift::Ror, R11, Heap::CARD_OWNER_SHIFT as u8);
        self.alu(Alu::Cmp, R11, owner);
        self.jcc(Cond::Ne, slow);
        self.bind(store);
    }

    const fn new() -> Self {
        Self {
            hot: Vec::new(),
            cold: Vec::new(),
            section: Section::Hot,
            labels: Vec::new(),
            fixups: Vec::new(),
            short: Vec::new(),
            branches: 0,
            pool: Vec::new(),
            ok: true,
        }
    }

    const fn bytes(&mut self) -> &mut Vec<u8> {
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
        let at = (self.section, self.bytes().len());
        self.labels[label.0] = Some(at);
    }

    /// Appends the instructions `emit` encodes; an encoding error fails the compilation.
    fn e(&mut self, emit: impl FnOnce(&mut Emitter<'_>)) {
        let mut buf = [0_u8; 64];
        let mut emitter = Emitter::new(&mut buf, 0);
        emit(&mut emitter);
        if let Ok(pos) = emitter.finish() {
            self.bytes().extend_from_slice(&buf[pos..]);
        } else {
            cold_path();
            self.ok = false;
        }
    }

    /// `[base + offset]`.
    fn m(&mut self, base: Gpr, offset: i64) -> Mem {
        if let Ok(disp) = i32::try_from(offset) {
            Mem::base(base, disp)
        } else {
            cold_path();
            self.ok = false;
            Mem::base(base, 0)
        }
    }

    /// `[base + index * scale + offset]`.
    fn mi(&mut self, base: Gpr, index: Gpr, scale: Scale, offset: i64) -> Mem {
        if let Some(mem) = i32::try_from(offset)
            .ok()
            .and_then(|disp| Mem::indexed(base, index, scale, disp))
        {
            mem
        } else {
            cold_path();
            self.ok = false;
            Mem::base(base, 0)
        }
    }

    /// Encodes a placeholder branch and records its trailing relative displacement.
    fn branch(&mut self, width: usize, target: Target, emit: impl FnOnce(&mut Emitter<'_>)) {
        self.e(emit);
        let field = self.bytes().len() - width;
        self.fixups.push((self.section, field, width, target));
    }

    /// Whether the next branch to a label takes the `rel8` form.
    fn next_short(&mut self) -> bool {
        let short = self.short.get(self.branches).copied().unwrap_or(false);
        self.branches += 1;
        short
    }

    fn jmp(&mut self, label: Label) {
        if self.next_short() {
            self.branch(1, Target::Label(label), |e| forms::jmp_rel8_64(e, 0));
        } else {
            self.branch(4, Target::Label(label), |e| forms::jmp_rel32_64(e, 0));
        }
    }

    fn jcc(&mut self, cond: Cond, label: Label) {
        if self.next_short() {
            self.branch(1, Target::Label(label), |e| e.jcc_rel8(cond, 0));
        } else {
            self.branch(4, Target::Label(label), |e| e.jcc_rel32(cond, 0));
        }
    }

    fn jmp_far(&mut self, far: Far) {
        self.branch(4, Target::Far(far), |e| forms::jmp_rel32_64(e, 0));
    }

    fn call_far(&mut self, far: Far) {
        self.branch(4, Target::Far(far), |e| forms::call_rel32_64(e, 0));
    }

    /// Jumps to a runtime stub that usually continues elsewhere (a transfer into other
    /// baseline code), with the address after the jump pushed as its return address for
    /// the miss. Not a `call`: each `call` whose stub leaves by jumping strands an entry on
    /// the return stack buffer, and every `ret` below it then mispredicts: the trampoline's
    /// return to Rust and each Rust frame above it. Clobbers `r11`.
    fn jump_linked(&mut self, far: Far) {
        self.e(|e| e.lea(X, R11, Mem::rip(0)));
        let field = self.bytes().len() - 4;
        self.e(|e| e.push_r(R11));
        self.jmp_far(far);
        let after = self.bytes().len();
        let disp = i32::try_from(after - field - 4).expect("two instructions");
        self.bytes()[field..field + 4].copy_from_slice(&disp.to_le_bytes());
    }

    fn ld(&mut self, rd: Gpr, base: Gpr, offset: i64) {
        let mem = self.m(base, offset);
        self.e(|e| e.mov_rm(X, rd, mem));
    }

    fn st(&mut self, rs: Gpr, base: Gpr, offset: i64) {
        let mem = self.m(base, offset);
        self.e(|e| e.mov_mr(X, mem, rs));
    }

    /// A 32-bit load (zero-extended).
    fn ld32(&mut self, rd: Gpr, base: Gpr, offset: i64) {
        let mem = self.m(base, offset);
        self.e(|e| e.mov_rm(W, rd, mem));
    }

    fn st32(&mut self, rs: Gpr, base: Gpr, offset: i64) {
        let mem = self.m(base, offset);
        self.e(|e| e.mov_mr(W, mem, rs));
    }

    /// A zero-extended byte load.
    fn ldb(&mut self, rd: Gpr, base: Gpr, offset: i64) {
        let mem = self.m(base, offset);
        self.e(|e| e.movzx_rm(W, rd, Ext::Byte, mem));
    }

    /// A zero-extended 16-bit load.
    fn ldh(&mut self, rd: Gpr, base: Gpr, offset: i64) {
        let mem = self.m(base, offset);
        self.e(|e| e.movzx_rm(W, rd, Ext::Word, mem));
    }

    fn sth(&mut self, rs: Gpr, base: Gpr, offset: i64) {
        let mem = self.m(base, offset);
        self.e(|e| e.mov_mr16(mem, rs));
    }

    fn mov(&mut self, rd: Gpr, rs: Gpr) {
        if rd != rs {
            self.e(|e| e.mov_rr(X, rd, rs));
        }
    }

    /// `rd = value`, flags kept: a 32-bit immediate form, else a load from the constant
    /// pool (7 bytes against `movabs`'s 10).
    fn imm(&mut self, rd: Gpr, value: u64) {
        if u32::try_from(value).is_ok() || i32::try_from(value as i64).is_ok() {
            self.e(|e| e.load_imm(rd, value, true));
        } else {
            self.pooled(value, |e, mem| e.mov_rm(X, rd, mem));
        }
    }

    /// Emits `emit` with a `[rip + disp32]` operand (its last four bytes) addressing the pool
    /// entry of `value`.
    fn pooled(&mut self, value: u64, emit: impl FnOnce(&mut Emitter<'_>, Mem)) {
        let index = if let Some(index) = self.pool.iter().position(|&entry| entry == value) {
            index
        } else {
            self.pool.push(value);
            self.pool.len() - 1
        };
        self.e(|e| emit(e, Mem::rip(0)));
        let at = (self.section, self.bytes().len() - 4);
        self.fixups.push((at.0, at.1, 4, Target::Pool(index)));
    }

    fn lea(&mut self, rd: Gpr, base: Gpr, offset: i64) {
        let mem = self.m(base, offset);
        self.e(|e| e.lea(X, rd, mem));
    }

    /// `cmp reg, value` (a pool operand beyond a sign-extended 32-bit immediate; `reg` is not
    /// `r11`).
    fn cmpi(&mut self, reg: Gpr, value: u64) {
        match i32::try_from(value as i64) {
            Ok(imm) => self.e(|e| e.alu_ri(Alu::Cmp, X, reg, imm)),
            Err(_) => self.pooled(value, |e, mem| e.alu_rm(Alu::Cmp, X, reg, mem)),
        }
    }

    /// `cmp reg32, value`.
    fn cmpi32(&mut self, reg: Gpr, value: u32) {
        self.e(|e| e.alu_ri(Alu::Cmp, W, reg, value as i32));
    }

    /// `cmp dword [base + offset], value`.
    fn cmpm32(&mut self, base: Gpr, offset: i64, value: u32) {
        let mem = self.m(base, offset);
        self.e(|e| e.alu_mi(Alu::Cmp, W, mem, value as i32));
    }

    /// `test dword [base + offset], mask`.
    fn testm32(&mut self, base: Gpr, offset: i64, mask: u32) {
        let mem = self.m(base, offset);
        self.e(|e| e.test_mi(W, mem, mask as i32));
    }

    /// `cmp reg, [base + offset]`.
    fn cmpm(&mut self, reg: Gpr, base: Gpr, offset: i64) {
        let mem = self.m(base, offset);
        self.e(|e| e.alu_rm(Alu::Cmp, X, reg, mem));
    }

    /// `cmp reg32, dword [base + offset]`.
    fn cmpm_w(&mut self, reg: Gpr, base: Gpr, offset: i64) {
        let mem = self.m(base, offset);
        self.e(|e| e.alu_rm(Alu::Cmp, W, reg, mem));
    }

    fn alu(&mut self, op: Alu, rd: Gpr, rs: Gpr) {
        self.e(|e| e.alu_rr(op, X, rd, rs));
    }

    fn alui(&mut self, op: Alu, rd: Gpr, value: i32) {
        self.e(|e| e.alu_ri(op, X, rd, value));
    }

    fn test(&mut self, reg: Gpr) {
        self.e(|e| e.test_rr(X, reg, reg));
    }

    fn shift(&mut self, op: Shift, reg: Gpr, count: u8) {
        self.e(|e| e.shift_ri(op, X, reg, count));
    }

    /// `rd = rs >> 47`: the tag of a value.
    fn tag(&mut self, rd: Gpr, rs: Gpr) {
        self.mov(rd, rs);
        self.shift(Shift::Shr, rd, 47);
    }

    /// `rd` = the payload of `rs` when its tag is `hi`; else branches to `miss`. Subtracting
    /// the tag leaves a payload below `2**47` only for that tag.
    fn exact_payload(&mut self, rd: Gpr, rs: Gpr, hi: u64, miss: Label) {
        self.mov(rd, rs);
        self.pooled(hi << 47, |e, mem| e.alu_rm(Alu::Sub, X, rd, mem));
        self.pooled(1 << 47, |e, mem| e.alu_rm(Alu::Cmp, X, rd, mem));
        self.jcc(Cond::Ae, miss);
    }

    /// `rd = rs & PAYLOAD_MASK`.
    fn payload(&mut self, rd: Gpr, rs: Gpr) {
        self.mov(rd, rs);
        self.shift(Shift::Shl, rd, 17);
        self.shift(Shift::Shr, rd, 17);
    }

    /// `rd` = the sign-extended payload of the immediate int in `rs`.
    fn sext(&mut self, rd: Gpr, rs: Gpr) {
        self.mov(rd, rs);
        self.shift(Shift::Shl, rd, 17);
        self.shift(Shift::Sar, rd, 17);
    }

    /// `rd |= INT_TAG` (a pool operand).
    fn int_tag(&mut self, rd: Gpr) {
        self.pooled(INT_TAG, |e, mem| e.alu_rm(Alu::Or, X, rd, mem));
    }

    /// 32-bit `add dword [base + offset], delta`.
    fn bump(&mut self, base: Gpr, offset: i64, delta: i32) {
        let mem = self.m(base, offset);
        self.e(|e| e.alu_mi(Alu::Add, W, mem, delta));
    }

    /// 64-bit `add qword [base + offset], 1`.
    fn count(&mut self, base: Gpr, offset: i64) {
        let mem = self.m(base, offset);
        self.e(|e| e.alu_mi(Alu::Add, X, mem, 1));
    }

    /// Branches to `to` unless `VmThread::baseline_allowed` (at TH) is set.
    fn unless_allowed(&mut self, to: Label) {
        let allowed = self.m(TH, ALLOWED);
        self.e(|e| e.alu_mi8(Alu::Cmp, allowed, 0));
        self.jcc(Cond::E, to);
    }

    /// The code: both sections, labels resolved; with the label positions and the runtime
    /// branches (`rel32` fields), in bytes, and per branch to a label whether its displacement
    /// fits `rel8` (it still does once other branches shrink: distances only get shorter).
    fn finish(mut self) -> Option<Finished> {
        let hot_len = self.hot.len();
        let position = |at: (Section, usize)| match at.0 {
            Section::Hot => at.1,
            Section::Cold => hot_len + at.1,
        };
        let mut bytes = core::mem::take(&mut self.hot);
        bytes.append(&mut self.cold);
        // The constant pool, 8-byte aligned (`int3` padding).
        bytes.resize(bytes.len().next_multiple_of(8), 0xcc);
        let pool = bytes.len();
        for &value in &self.pool {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        let mut far = Vec::new();
        let mut fits = Vec::new();
        for &(section, index, width, target) in &self.fixups {
            let at = position((section, index));
            match target {
                Target::Label(label) => {
                    let to = position(self.labels[label.0]?);
                    let disp = to as i64 - (at + width) as i64;
                    fits.push(i8::try_from(disp).is_ok());
                    if width == 1 {
                        bytes[at] = i8::try_from(disp).ok()?.to_le_bytes()[0];
                    } else {
                        let disp = i32::try_from(disp).ok()?;
                        bytes[at..at + 4].copy_from_slice(&disp.to_le_bytes());
                    }
                }
                Target::Far(target) => far.push((at, target)),
                Target::Pool(index) => {
                    let disp = i32::try_from((pool + index * 8) as i64 - (at + 4) as i64).ok()?;
                    bytes[at..at + 4].copy_from_slice(&disp.to_le_bytes());
                }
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
        Some(Finished {
            bytes,
            labels,
            far,
            fits,
            pool,
        })
    }
}

/// What [`Asm::finish`] produces.
struct Finished {
    bytes: Vec<u8>,
    /// Label positions in bytes.
    labels: Vec<usize>,
    /// The runtime branches' `rel32` fields.
    far: Vec<(usize, Far)>,
    /// Per branch to a label: whether its displacement fits `rel8`.
    fits: Vec<bool>,
    /// Bytes before the constant pool.
    pool: usize,
}

/// Points the `rel32` field at byte `offset` of `code` (which will run at `at`) to `target`.
pub fn link(code: &mut [u8], offset: usize, at: usize, target: usize) -> bool {
    let Some(field) = code.get_mut(offset..offset + 4) else {
        return false;
    };
    let Ok(disp) = i32::try_from(target as i64 - (at as i64 + 4)) else {
        return false;
    };
    field.copy_from_slice(&disp.to_le_bytes());
    true
}

/// The signature of the Rust halves [`step`] and [`service`].
type HelperFn =
    unsafe extern "C" fn(*const Shared, *mut Thread, *const Ins, *mut Value, *const Ins) -> u64;

/// Opens an activation's frame below the entry's return address (or the trampoline's saved
/// registers) with the shared block, the dispatch table (`r12`), TH, the quick-step table
/// and the interpreter link in their slots (clobbers `r10`).
fn activation_frame(asm: &mut Asm) {
    asm.e(|e| e.alu_ri(Alu::Sub, X, RSP, ACTIVATION));
    asm.st(SHARED, RSP, F_SHARED);
    asm.st(R12, RSP, F_TABLE);
    asm.st(TH, RSP, F_TH);
    asm.ld(R10, SHARED, SHARED_QUICK);
    asm.st(R10, RSP, F_QUICK);
    // The direct tail entry does not have the C trampoline's saved rbp. Keep the
    // hoisted pointer in the activation instead of borrowing the caller's frame pointer.
    asm.ld(R10, TH, TH_INTERP);
    asm.st(R10, RSP, F_INTERP);
}

/// The runtime stubs of an area (design §4.2, §4.3, §8.3), for the tier whose shared block is
/// at `shared`.
pub fn runtime(shared: *const Shared) -> Option<(Vec<u8>, RuntimeOffsets)> {
    // SAFETY: the tier passes its live shared block.
    let counting = unsafe { (*shared).count_transitions };
    let count = |asm: &mut Asm, offset: i64| {
        if counting {
            asm.count(SHARED, offset);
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

    // The direct entry, tail-called as a handler: r12 = the claimed slot, r13 BASE, r14
    // KBASE, r15 the dispatch table, rdi th; `[rsp]` is the driver's return address.
    asm.bind(direct);
    asm.mov(RAX, R12);
    asm.mov(R12, HTABLE);
    asm.mov(TH, HTH);
    asm.ld(SHARED, RAX, SLOT_RUNNING);
    activation_frame(&mut asm);
    asm.bump(SHARED, SHARED_RUNNING, 1);
    count(&mut asm, SHARED_ENTRIES);
    asm.ldb(R10, TH, ALLOWED);
    asm.e(|e| e.test_rr(W, R10, R10));
    asm.jcc(Cond::E, decline);
    let mcode = asm.m(RAX, SLOT_MCODE);
    asm.e(|e| e.jmp_m(mcode));
    // Not now (a mode switched while the anchor was claimed): `claim` did `ENTER`'s work, so
    // the interpreter continues after it.
    asm.bind(decline);
    asm.ld(RAX, RAX, SLOT_PC);
    asm.alui(Alu::Add, RAX, 4);
    asm.jmp(exit_continue);

    // The trampoline: `EnterFn` (th rdi, base rsi, mcode rdx, kbase rcx), System V.
    asm.bind(trampoline);
    for reg in SAVED {
        asm.e(|e| e.push_r(reg));
    }
    asm.imm(SHARED, shared.addr() as u64);
    asm.mov(TH, RDI);
    asm.mov(BASE, RSI);
    asm.mov(KBASE, RCX);
    asm.e(|e| e.alu_rr(Alu::Xor, W, R12, R12));
    activation_frame(&mut asm);
    asm.bump(SHARED, SHARED_RUNNING, 1);
    count(&mut asm, SHARED_ENTRIES);
    asm.e(|e| e.jmp_r(RDX));

    // Continue in the interpreter at `rax` in the frame at BASE.
    asm.bind(exit_continue);
    asm.st(RAX, TH, TH_PC);
    asm.st(BASE, TH, TH_BASE);
    asm.bump(SHARED, SHARED_RUNNING, -1);
    count(&mut asm, SHARED_EXITS);
    asm.ld(R12, RSP, F_TABLE);
    asm.test(R12);
    asm.jcc(Cond::E, tramp_continue);
    asm.ld(R11, BASE, FUNC);
    asm.payload(R11, R11);
    asm.ld(KBASE, R11, FUNC_KBASE);
    asm.ld32(HINS, RAX, 0);
    asm.lea(R8, RAX, 4);
    asm.e(|e| e.movzx_rr(W, R11, Ext::Byte, HINS));
    let entry = asm.mi(R12, R11, Scale::S8, 0);
    asm.e(|e| e.mov_rm(X, R11, entry));
    asm.mov(HTH, TH);
    asm.mov(HTABLE, R12);
    asm.mov(HPC, R8);
    asm.e(|e| e.alu_ri(Alu::Add, X, RSP, ACTIVATION));
    asm.e(|e| e.jmp_r(R11));
    asm.bind(tramp_continue);
    asm.imm(RAX, u64::MAX);
    asm.bind(tramp_return);
    asm.e(|e| e.alu_ri(Alu::Add, X, RSP, ACTIVATION));
    for reg in SAVED.iter().rev() {
        asm.e(|e| e.pop_r(*reg));
    }
    asm.e(|e| e.ret());

    // Leave the driver with the word in `rax` (published boundary).
    asm.bind(exit_word);
    asm.bump(SHARED, SHARED_RUNNING, -1);
    count(&mut asm, SHARED_EXITS);
    asm.ld(R12, RSP, F_TABLE);
    asm.test(R12);
    asm.jcc(Cond::E, tramp_return);
    asm.mov(HTH, TH);
    asm.mov(HTABLE, R12);
    asm.mov(HPC, RAX);
    asm.e(|e| e.alu_ri(Alu::Add, X, RSP, ACTIVATION));
    asm.imm(R11, (vm::jit_api::jit_resume as *const () as usize) as u64);
    asm.e(|e| e.jmp_r(R11));

    // Move to the code of `rax` in the frame at BASE.
    asm.bind(transfer);
    asm.ld(R11, BASE, FUNC);
    asm.payload(R11, R11);
    asm.ld(KBASE, R11, FUNC_KBASE);
    asm.ldb(R10, TH, ALLOWED);
    asm.e(|e| e.test_rr(W, R10, R10));
    asm.jcc(Cond::E, exit_continue);
    // A generator can yield or resume at the other frame's traced loop header.
    let (mapped, run_trace) = (asm.label(), asm.label());
    // SAFETY: the tier's shared block outlives its runtime stubs.
    if unsafe { (*shared).traces } {
        asm.ldb(R10, RAX, 0);
        asm.cmpi32(R10, u32::from(vm::jit_api::JLOOP));
        asm.jcc(Cond::E, run_trace);
        // Real stitches use the driver anchor, floor-only JBASE uses the PC map.
        asm.cmpi32(R10, u32::from(vm::jit_api::JSTITCH));
        asm.jcc(Cond::E, exit_continue);
    }
    asm.ld(R11, KBASE, K_BASELINE);
    asm.test(R11);
    asm.jcc(Cond::E, traced);
    asm.bind(mapped);
    asm.mov(R10, RAX);
    let words = asm.m(R11, record_offsets::WORDS as i64);
    asm.e(|e| e.alu_rm(Alu::Sub, X, R10, words));
    asm.cmpm(R10, R11, record_offsets::NBYTES as i64);
    asm.jcc(Cond::Ae, exit_continue);
    asm.ld(R8, R11, record_offsets::MAP as i64);
    let map = asm.mi(R8, R10, Scale::S1, 0);
    asm.e(|e| e.mov_rm(W, R8, map));
    asm.e(|e| e.test_rr(W, R8, R8));
    asm.jcc(Cond::E, exit_continue);
    let start = asm.m(R11, record_offsets::START as i64);
    asm.e(|e| e.alu_rm(Alu::Add, X, R8, start));
    asm.e(|e| e.jmp_r(R8));
    // Code without machine code of this tier at a function-entry trace's anchor (a callee
    // entered from a template or a generic step): the trace runs from here, so its return
    // comes back through the transfer instead of the interpreter and a re-entry anchor. An
    // exit at the anchor itself continues in the interpreter, as it would there.
    asm.bind(traced);
    asm.ldb(R10, RAX, 0);
    asm.cmpi32(R10, u32::from(vm::jit_api::JENTER));
    asm.jcc(Cond::Ne, exit_continue);
    asm.bind(run_trace);
    asm.st(RAX, RSP, F_PC);
    asm.mov(RDX, RAX);
    asm.mov(RDI, SHARED);
    asm.mov(RSI, TH);
    asm.mov(RCX, BASE);
    asm.mov(R8, KBASE);
    asm.imm(R9, 0);
    let trace_entry: TraceFn = enter_trace;
    asm.imm(R11, (trace_entry as usize) as u64);
    asm.e(|e| e.call_r(R11));
    asm.test(RAX);
    asm.jcc(Cond::E, traced_not);
    asm.cmpi(RAX, STEP_TRANSFER);
    asm.jcc(Cond::Ne, leave);
    asm.ld(R10, TH, TH_PC);
    asm.cmpm(R10, RSP, F_PC);
    asm.jcc(Cond::Ne, leave);
    asm.ld(RAX, TH, TH_PC);
    asm.ld(BASE, TH, TH_BASE);
    asm.jmp(exit_continue);
    asm.bind(traced_not);
    asm.ld(RAX, RSP, F_PC);
    // As on arm64, run the mapped instruction once on a decline.
    asm.ld(R11, KBASE, K_BASELINE);
    asm.test(R11);
    asm.jcc(Cond::Ne, mapped);
    asm.jmp(exit_continue);

    // A generic run (`call`ed by a function's code, so the activation frame is 8 bytes up):
    // r12 = the first word's `pc` past its core word, rax = the run's stop word. The
    // handler gets the interpreter's registers (`ins` in esi, the stop as its table in r15,
    // TH in rdi); the tier's registers come back from the frame; the handler's status
    // returns in rax. `run_header` takes the canonical word in esi for a word that may
    // carry an anchor byte (a loop header, the entry, a call's return address).
    let frame = |slot: i64| slot + 8;
    // Under an anchor byte the word runs with the byte the anchor saved NOW
    // ([`anchored_byte`]): a site requickened since compilation runs its current plan's
    // handler (a handler trusts its site record to be of its own form), and none saved runs
    // the canonical word.
    asm.bind(run_canonical);
    asm.mov(R10, HINS);
    asm.ld32(HINS, HPC, -4);
    asm.e(|e| e.movzx_rr(W, R11, Ext::Byte, HINS));
    asm.e(|e| e.alu_ri(Alu::Sub, W, R11, i32::from(vm::jit_api::JLOOP)));
    asm.cmpi32(R11, u32::from(vm::jit_api::JBASE - vm::jit_api::JLOOP));
    asm.e(|e| e.cmov_rr(Cond::Be, W, HINS, R10));
    asm.jmp(run_common);
    asm.bind(run_header);
    asm.mov(R10, HINS);
    asm.ld32(HINS, HPC, -4);
    asm.e(|e| e.movzx_rr(W, R11, Ext::Byte, HINS));
    let jloop = i32::from(vm::jit_api::JLOOP);
    asm.e(|e| e.alu_ri(Alu::Sub, W, R11, jloop));
    asm.cmpi32(R11, u32::from(vm::jit_api::JBASE - vm::jit_api::JLOOP));
    asm.jcc(Cond::A, run_common);
    asm.e(|e| e.push_r(RAX));
    asm.e(|e| e.push_r(R10));
    asm.e(|e| e.alu_ri(Alu::Sub, X, RSP, 8));
    asm.mov(RDI, TH);
    asm.lea(RSI, HPC, -4);
    let saved: unsafe extern "C" fn(*mut Thread, *const Ins) -> u64 = anchored_byte;
    asm.imm(R11, (saved as usize) as u64);
    asm.e(|e| e.call_r(R11));
    asm.e(|e| e.alu_ri(Alu::Add, X, RSP, 8));
    asm.e(|e| e.pop_r(HINS));
    asm.mov(RCX, RAX);
    asm.e(|e| e.pop_r(RAX));
    asm.cmpi(RCX, 0xff);
    asm.jcc(Cond::A, run_common);
    asm.e(|e| e.alu_ri(Alu::And, W, HINS, !0xff));
    asm.e(|e| e.alu_rr(Alu::Or, W, HINS, RCX));
    asm.jmp(run_common);
    asm.bind(run);
    asm.ld32(HINS, HPC, -4);
    asm.bind(run_common);
    asm.e(|e| e.movzx_rr(W, R11, Ext::Byte, HINS));
    asm.ld(R10, RSP, frame(F_QUICK));
    let handler = asm.mi(R10, R11, Scale::S8, 0);
    asm.e(|e| e.mov_rm(X, R11, handler));
    asm.st(BASE, RSP, frame(F_BASE));
    asm.st(KBASE, RSP, frame(F_KBASE));
    asm.mov(HTH, TH);
    asm.mov(HTABLE, RAX);
    asm.e(|e| e.alu_ri(Alu::Sub, X, RSP, 8));
    asm.e(|e| e.call_r(R11));
    asm.e(|e| e.alu_ri(Alu::Add, X, RSP, 8));
    asm.ld(SHARED, RSP, frame(F_SHARED));
    asm.ld(TH, RSP, frame(F_TH));
    asm.ld(BASE, RSP, frame(F_BASE));
    asm.ld(KBASE, RSP, frame(F_KBASE));
    asm.e(|e| e.ret());

    // After a generic step that did not fall through: `rax` is its status.
    asm.bind(leave);
    asm.cmpi(RAX, STEP_TRANSFER);
    asm.jcc(Cond::Ne, leave_other);
    asm.ld(RAX, TH, TH_PC);
    asm.ld(BASE, TH, TH_BASE);
    asm.jmp(transfer);
    asm.bind(leave_other);
    asm.cmpi(RAX, STEP_INTERPRET);
    asm.jcc(Cond::Ne, leave_word);
    asm.ld(RAX, TH, TH_PC);
    asm.ld(BASE, TH, TH_BASE);
    asm.jmp(exit_continue);
    asm.bind(leave_word);
    asm.ld(RAX, TH, TH_WORD);
    asm.jmp(exit_word);

    // The Rust halves, `call`ed from the functions (their `ret` returns into them).
    let step_fn: HelperFn = step;
    let service_fn: HelperFn = service;
    let recompile_fn: HelperFn = recompile;
    let trace_fn: TraceFn = enter_trace;
    for (label, helper) in [
        (step_stub, step_fn as usize),
        (service_stub, service_fn as usize),
        (recompile_stub, recompile_fn as usize),
        (trace_stub, trace_fn as usize),
    ] {
        asm.bind(label);
        asm.imm(R11, helper as u64);
        asm.e(|e| e.jmp_r(R11));
    }
    asm.bind(sample_stub);
    let sample_fn: SampleFn = sample;
    asm.imm(R11, (sample_fn as usize) as u64);
    asm.e(|e| e.jmp_r(R11));

    // The native return address is needed only on a miss. Remove it on a successful
    // transfer, so even a recursive compiled call consumes no native stack.
    // RDX = caller continuation, RCX = narrow canonical call word.
    let js_calls = [false, true].map(|method| {
        let (entry, adjust, miss, finish) = (asm.label(), asm.label(), asm.label(), asm.label());
        asm.bind(entry);
        asm.mov(R8, RCX);
        asm.shift(Shift::Shr, R8, 24);
        let address = asm.mi(BASE, R8, Scale::S8, 0);
        asm.e(|e| e.lea(X, R8, address));
        asm.ld(R9, R8, -16);
        asm.tag(RAX, R9);
        asm.cmpi(RAX, FUNC_HI);
        asm.jcc(Cond::Ne, miss);
        asm.payload(R10, R9);
        asm.mov(RSI, RCX);
        asm.shift(Shift::Shr, RSI, 16);
        asm.alui(Alu::And, RSI, 255);
        if method {
            let (receiver, compare) = (asm.label(), asm.label());
            asm.imm(R11, NO_SELF);
            asm.cmpm(R11, R8, 0);
            asm.jcc(Cond::Ne, receiver);
            asm.alui(Alu::Add, R8, 8);
            asm.ld(RAX, R10, FUNC_KBASE);
            asm.ldh(RAX, RAX, K_ARITY);
            asm.jmp(compare);
            asm.bind(receiver);
            asm.alui(Alu::Add, RSI, 1);
            asm.ld(RAX, R10, FUNC_KBASE);
            asm.ldh(RAX, RAX, K_RECEIVER_ARITY);
            asm.bind(compare);
        } else {
            asm.ld(RAX, R10, FUNC_KBASE);
            asm.ldh(RAX, RAX, K_ARITY);
        }
        let bound = asm.label();
        asm.alu(Alu::Cmp, RAX, RSI);
        asm.jcc(Cond::E, bound);
        // Missing parameters (or no fast arity at all) take the runtime's binder.
        asm.jcc(Cond::A, adjust);
        // More arguments than parameters: JS code binds the first `arity` and drops the
        // rest, which nothing reads (a fast arity rules out `arguments` and rest
        // parameters). Python code raises, through the runtime path.
        asm.ld(R11, R10, FUNC_CODE);
        asm.testm32(R11, vm::code::Code::FLAGS_OFFSET as i64, compiler::CodeFlags::JS.bits());
        asm.jcc(Cond::E, adjust);
        asm.mov(RSI, RAX);
        asm.bind(bound);
        asm.ld32(RDI, TH, TH_DEPTH);
        asm.cmpm_w(RDI, TH, TH_LIMIT);
        asm.jcc(Cond::Ae, miss);
        asm.alui(Alu::Add, RDI, 1);
        asm.st32(RDI, TH, TH_DEPTH);
        asm.mov(RAX, RCX);
        asm.shift(Shift::Shr, RAX, 8);
        asm.alui(Alu::And, RAX, 255);
        asm.shift(Shift::Shl, RSI, 32);
        asm.alu(Alu::Or, RAX, RSI);
        asm.st(BASE, R8, CALLER_BASE);
        asm.st(RDX, R8, RET);
        asm.st(R9, R8, FUNC);
        asm.st(RAX, R8, INFO);
        asm.mov(BASE, R8);
        asm.jmp(finish);
        asm.bind(adjust);
        asm.mov(RDI, TH);
        asm.mov(RSI, BASE);
        let helper = if method { js::push_call::<true> as *const () } else { js::push_call::<false> as *const () };
        asm.imm(R11, helper.addr() as u64);
        asm.alui(Alu::Sub, RSP, 8);
        asm.e(|e| e.call_r(R11));
        asm.alui(Alu::Add, RSP, 8);
        asm.test(RAX);
        asm.jcc(Cond::E, miss);
        asm.mov(BASE, RAX);
        asm.ld(RAX, BASE, FUNC);
        asm.payload(R10, RAX);
        asm.bind(finish);
        asm.alui(Alu::Add, RSP, 8);
        asm.ld(KBASE, R10, FUNC_KBASE);
        asm.ld(RAX, KBASE, K_ENTRY);
        asm.unless_allowed(exit_continue);
        asm.ld(R11, KBASE, K_BASELINE);
        asm.test(R11);
        asm.jcc(Cond::E, transfer);
        let target = asm.m(R11, record_offsets::ENTRY as i64);
        asm.e(|e| e.jmp_m(target));
        asm.bind(miss);
        asm.e(|e| e.ret());
        entry
    });
    // Each site passes the Rust leaf's ABI. A native hit returns straight to the site;
    // a miss tail-calls the existing runtime probe with its arguments unchanged.
    let js_slots = js::Slot::ALL.map(|slot| {
        let (entry, probe, result, miss) = (asm.label(), asm.label(), asm.label(), asm.label());
        asm.bind(entry);
        let store = matches!(slot, js::Slot::SetProp | js::Slot::SetElem);
        let property = !matches!(slot, js::Slot::GetElem | js::Slot::SetElem);
        if property { asm.js_dict_slot(store, slot == js::Slot::GetProp, probe); } else { asm.js_array_slot(store, probe); }
        asm.bind(result);
        if store { asm.imm(RAX, NONE); }
        if slot == js::Slot::LoadMethod { asm.js_method_window(miss); }
        asm.e(|e| e.ret());
        asm.bind(probe);
        if !store {
            asm.js_hash_read(property, miss);
            asm.jmp(result);
        }
        asm.bind(miss);
        asm.imm(R11, slot.helper().addr() as u64);
        asm.e(|e| e.jmp_r(R11));
        entry
    });
    // The shared slow paths (`Cold`). A site `call`s one and gets r11 back: 0 when the
    // instruction completed and the tier is still allowed (continue after it), 1 for its
    // generic step, 2 when the tier was switched off (continue in the interpreter after it).
    // A raise or a recompilation leaves from here. The helpers' sites pass the instruction's
    // execution address in r10 and its destination's byte offset in r9, which the stub keeps
    // on the stack across the call (aligning it again after the `call`'s return address).
    let (finish, missing, raise, off) = (asm.label(), asm.label(), asm.label(), asm.label());
    let mut miss_count = None;
    let cold = Cold::ALL.map(|cold| {
        let entry = asm.label();
        asm.bind(entry);
        let helper = match cold {
            Cold::Bigint => {
                // Two heap operands in rax and rcx, the operator in r8d.
                for reg in [RAX, RCX] {
                    asm.tag(RDX, reg);
                    asm.cmpi(RDX, HEAP_HI);
                    asm.jcc(Cond::Ne, missing);
                }
                asm.mov(RSI, RAX);
                asm.mov(RDX, RCX);
                asm.mov(RCX, R8);
                let helper: unsafe extern "C" fn(*mut Thread, Value, Value, u32) -> u64 = js::bigint_binop;
                helper as usize
            }
            Cold::Concat => {
                // A string operand in rsi or rdx.
                let call = asm.label();
                asm.tag(RCX, RSI);
                asm.cmpi(RCX, STR_HI);
                asm.jcc(Cond::E, call);
                asm.tag(RCX, RDX);
                asm.cmpi(RCX, STR_HI);
                asm.jcc(Cond::Ne, missing);
                asm.bind(call);
                let helper: unsafe extern "C" fn(*mut Thread, Value, Value) -> u64 = js::concat;
                helper as usize
            }
            Cold::IcMiss => {
                // The miss counter's address in r11, the misses to add in ecx (1 from this
                // entry), the instruction's address in rdx: when the count crosses
                // `RECOMPILE_MISSES` the code is compiled again before it, else the stub
                // returns.
                let (add, recompile) = (asm.label(), asm.label());
                asm.e(|e| e.load_imm(RCX, 1, false));
                // `Misses` is a stub of its own, so a region of its own to the crash unwinder,
                // which decodes forward within one region: jump there, don't fall through.
                asm.jmp(add);
                asm.bind(add);
                asm.ld32(RAX, R11, 0);
                asm.e(|e| e.alu_rr(Alu::Add, W, RAX, RCX));
                asm.st32(RAX, R11, 0);
                asm.e(|e| e.alu_ri(Alu::Sub, W, RAX, RECOMPILE_MISSES as i32));
                asm.e(|e| e.alu_rr(Alu::Cmp, W, RAX, RCX));
                asm.jcc(Cond::B, recompile);
                asm.e(|e| e.ret());
                asm.bind(recompile);
                asm.e(|e| e.alu_ri(Alu::Add, X, RSP, 8));
                asm.mov(RDI, SHARED);
                asm.mov(RSI, TH);
                asm.mov(RCX, BASE);
                asm.imm(R8, 0);
                asm.branch(4, Target::Label(recompile_stub), |e| forms::call_rel32_64(e, 0));
                asm.jmp(leave);
                miss_count = Some(add);
                return entry;
            }
            // Bound inside `IcMiss`, which comes first.
            Cold::Misses => return miss_count.unwrap_or(entry),
        };
        asm.st(R10, TH, TH_PC);
        asm.st(BASE, TH, TH_BASE);
        asm.e(|e| e.push_r(R9));
        asm.mov(RDI, TH);
        asm.imm(R11, helper as u64);
        asm.e(|e| e.call_r(R11));
        asm.e(|e| e.pop_r(R9));
        asm.jmp(finish);
        entry
    });
    asm.bind(finish);
    asm.cmpi(RAX, Value::MISSING.to_bits());
    asm.jcc(Cond::E, missing);
    asm.cmpi(RAX, Value::ERR.to_bits());
    asm.jcc(Cond::E, raise);
    let slot = asm.mi(BASE, R9, Scale::S1, 0);
    asm.e(|e| e.mov_mr(X, slot, RAX));
    asm.unless_allowed(off);
    asm.e(|e| e.load_imm(R11, 0, true));
    asm.e(|e| e.ret());
    asm.bind(off);
    asm.e(|e| e.load_imm(R11, 2, true));
    asm.e(|e| e.ret());
    asm.bind(missing);
    asm.e(|e| e.load_imm(R11, 1, true));
    asm.e(|e| e.ret());
    asm.bind(raise);
    asm.e(|e| e.alu_ri(Alu::Add, X, RSP, 8));
    asm.imm(RAX, vm::jit_api::EXIT_RAISE);
    asm.jmp(exit_word);
    let labels = asm.labels.clone();
    let Finished {
        bytes,
        labels: positions,
        far,
        ..
    } = asm.finish()?;
    if !far.is_empty() || labels.iter().any(Option::is_none) {
        return None;
    }
    let at = |label: Label| positions[label.0];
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
            cold: cold.map(at),
        },
    ))
}

/// One function being compiled.
/// Value already live in `RAX` on linear fall-through from the preceding instruction's hot path.
/// `Int(slot)` also guarantees `RAX` is a proven immediate int with `RDX` holding `INT_HI`.
/// Non-fall-through entries (jumps, slow paths, transfers, OSR, trace exits) enter at
/// `self.pcs[pc]`, which reloads and validates from the frame slot.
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
    /// After a generic step that left the driver: `rax` holds the word.
    to_word: Label,
    /// `EXIT_RAISE` through [`Self::to_word`], shared by the code's raising sites.
    to_raise: Label,
    /// After a generic run that did not reach its stop: `rax` holds `STEP_EXIT` (the
    /// boundary is published) or a driver word.
    to_exited: Label,
    /// The instructions compiled as generic steps, with their (quickened) opcodes.
    generic: Vec<(usize, Op)>,
    /// The generic runs found by the first pass.
    runs: Runs,
    /// Register-cached result of the immediately preceding hot instruction.
    cached: Cached,
}

/// Compiles the code object `input` describes: a first pass finds the generic instructions,
/// a second one hands each run of them to the interpreter in one generic step
/// (`--baseline-stress` steps each instruction alone).
/// Each layout is assembled twice: with `rel32` branches, then with `rel8` for the branches
/// that pass found in range.
pub fn assemble(input: &Input<'_>) -> Option<Assembled> {
    let (first, fits) = compile(input, Runs::default(), Vec::new())?;
    if input.stress || first.generic.is_empty() {
        return compile(input, Runs::default(), fits).map(|(assembled, _)| assembled);
    }
    let runs = Runs::of(input.canon, &first.generic)?;
    let (_, fits) = compile(input, runs.clone(), Vec::new())?;
    compile(input, runs, fits).map(|(assembled, _)| assembled)
}

/// One pass of [`assemble`] with the generic runs `runs` and the `rel8` branches `short`;
/// with which branches would fit `rel8`.
fn compile(input: &Input<'_>, runs: Runs, short: Vec<bool>) -> Option<(Assembled, Vec<bool>)> {
    let words = input.canon.len();
    let mut asm = Asm::new();
    asm.short = short;
    let pcs: Vec<Label> = (0..=words).map(|_| asm.label()).collect();
    let [to_transfer, to_continue, to_leave, to_word, to_raise, to_exited] =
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
        to_raise,
        to_exited,
        generic: Vec::new(),
        runs,
        cached: Cached::None,
    };
    let asm = &mut compiler.asm;
    asm.bind(to_transfer);
    asm.jmp_far(Far::Transfer);
    asm.bind(to_continue);
    asm.jmp_far(Far::ExitContinue);
    asm.bind(to_leave);
    asm.jmp_far(Far::Leave);
    asm.bind(to_word);
    asm.jmp_far(Far::ExitWord);
    asm.bind(to_raise);
    asm.imm(RAX, vm::jit_api::EXIT_RAISE);
    asm.jmp_far(Far::ExitWord);
    asm.bind(to_exited);
    asm.cmpi(RAX, u64::MAX);
    asm.jcc(Cond::Ne, to_word);
    asm.ld(RAX, TH, TH_PC);
    asm.ld(BASE, TH, TH_BASE);
    asm.jmp_far(Far::Transfer);
    let mut starts = Vec::new();
    let mut pc = 0;
    while pc < words {
        let len = instruction_len(input.canon, pc)?;
        if pc + len > words {
            cold_path();
            return None;
        }
        starts.push(pc);
        let incoming = compiler.cached;
        compiler.cached = Cached::None;
        compiler.instruction(pc, len, incoming);
        pc += len;
    }
    let end = compiler.pcs[words];
    compiler.asm.bind(end);
    compiler.asm.e(|e| e.int3());
    let pcs = compiler.pcs.clone();
    let generic = core::mem::take(&mut compiler.generic);
    let Finished {
        bytes,
        labels: positions,
        far,
        fits,
        pool,
    } = compiler.asm.finish()?;
    let mut map = vec![0_u32; words];
    for start in starts {
        map[start] = u32::try_from(positions[pcs[start].0]).ok()?;
    }
    let hot = positions[pcs[words].0];
    Some((
        Assembled {
            bytes,
            map,
            far,
            generic,
            hot,
            pool,
        },
        fits,
    ))
}

/// The signed condition under which two shifted int payloads compare as `cmp`.
const fn js_cond(cmp: JsCmp) -> Cond {
    match cmp {
        JsCmp::Eq => Cond::E,
        JsCmp::Ne => Cond::Ne,
        JsCmp::Lt => Cond::L,
        JsCmp::Le => Cond::Le,
        JsCmp::Gt => Cond::G,
        JsCmp::Ge => Cond::Ge,
    }
}

impl Compiler<'_, '_> {
    /// Binds `self.pcs[pc]` at the current hot cursor if not already bound.
    fn bind_here(&mut self, pc: usize) {
        if self.asm.labels[self.pcs[pc].0].is_none() {
            self.asm.bind(self.pcs[pc]);
        }
    }

    /// The template of the instruction at word `pc`, `len` words long.
    fn instruction(&mut self, pc: usize, len: usize, mut incoming: Cached) {
        if self.input.entry_traces && self.input.shape.returns[pc] {
            self.bind_here(pc);
            incoming = Cached::None;
            // A native or inline call can fall through without visiting transfer.
            self.asm.lea(RAX, KBASE, self.delta(pc));
            self.asm.ldb(R10, RAX, 0);
            self.asm.cmpi32(R10, u32::from(vm::jit_api::JSTITCH));
            self.asm.jcc(Cond::E, self.to_continue);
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
            self.generic_run(pc, len, op);
        }
        debug_assert!(self.asm.labels[self.pcs[pc].0].is_some());
    }

    /// A frame change of code compiled while the CPU sampler runs: the timer's pending request
    /// (`Thread::POLL_CPU_PROFILE`) takes its sample before the instruction ([`sample`]),
    /// charging `charge`'s frame. Nothing is live in scratch registers at an instruction's start.
    fn sample_point(&mut self, pc: usize, charge: Charge) {
        let take = self.asm.label();
        let back = self.asm.label();
        self.asm.testm32(TH, TH_POLL, Thread::POLL_CPU_PROFILE);
        self.asm.jcc(Cond::Ne, take);
        self.asm.bind(back);
        let section = core::mem::replace(&mut self.asm.section, Section::Cold);
        self.asm.bind(take);
        self.helper_args(pc, None);
        self.asm.imm(R8, u64::from(charge == Charge::Caller));
        self.asm.call_far(Far::Sample);
        self.asm.jmp(back);
        self.asm.section = section;
    }

    /// The generic instruction at `pc` (quickened opcode `op`) and the rest of its run in one
    /// step, then the run's stop (as the arm64 backend).
    fn generic_run(&mut self, pc: usize, len: usize, op: Op) {
        let (stop, quickening) = self
            .runs
            .at(pc)
            .unwrap_or_else(|| (pc + len, u32::from(quickens(op))));
        if quickening > 0 {
            self.count_misses(pc, quickening);
        }
        self.emit_step(pc, len, false, stop);
        if stop != pc + len {
            self.asm.jmp(self.pcs[stop]);
        }
    }

    /// Adds `count` to the inline-cache misses; crossing [`RECOMPILE_MISSES`] compiles the code
    /// again before the instruction at `pc` runs.
    fn count_misses(&mut self, pc: usize, count: u32) {
        let count = count.min(4095);
        if self.asm.section == Section::Cold {
            // Already out of line (a slow path): the shared counter, which runs the
            // recompilation when crossing and else returns.
            self.asm.imm(R11, self.input.misses as u64);
            self.asm.e(|e| e.load_imm(RCX, u64::from(count), false));
            self.asm.lea(RDX, KBASE, self.delta(pc));
            self.asm.call_far(Far::Cold(Cold::Misses));
            return;
        }
        self.asm.imm(R11, self.input.misses as u64);
        self.asm.ld32(RCX, R11, 0);
        self.asm.e(|e| e.alu_ri(Alu::Add, W, RCX, count as i32));
        self.asm.st32(RCX, R11, 0);
        self.asm
            .e(|e| e.alu_ri(Alu::Sub, W, RCX, RECOMPILE_MISSES as i32));
        self.asm.cmpi32(RCX, count);
        let recompile = self.asm.label();
        self.asm.jcc(Cond::B, recompile);
        self.asm.section = Section::Cold;
        self.asm.bind(recompile);
        self.recompile_call(pc);
        self.asm.section = Section::Hot;
    }

    /// Calls [`super::recompile`] for the instruction at `pc` (nothing of it has run), then
    /// the transfer to it.
    fn recompile_call(&mut self, pc: usize) {
        self.helper_args(pc, None);
        self.asm.call_far(Far::Recompile);
        self.asm.jmp(self.to_leave);
    }

    /// The [`HelperFn`] arguments: the shared block, TH, the execution-copy address of word
    /// `pc`, BASE and the address of word `stop` (null without).
    fn helper_args(&mut self, pc: usize, stop: Option<usize>) {
        self.asm.mov(RDI, SHARED);
        self.asm.mov(RSI, TH);
        self.asm.lea(RDX, KBASE, self.delta(pc));
        self.asm.mov(RCX, BASE);
        match stop {
            Some(stop) => self.asm.lea(R8, KBASE, self.delta(stop)),
            None => self.asm.imm(R8, 0),
        }
    }

    /// The execution-copy address of word `pc`, relative to KBASE.
    const fn delta(&self, pc: usize) -> i64 {
        self.input.pc_delta(pc)
    }

    /// The generic step of the instructions from `pc` (`len` words) up to the word `stop` in
    /// the current section; control falls through when it reached `stop` in the same frame.
    /// `miss`: the instruction at `pc` is a template's miss.
    fn emit_step(&mut self, pc: usize, len: usize, miss: bool, stop: usize) {
        if let Some(counters) = self.input.step_counts {
            let mut at = pc;
            while at < stop {
                let op = self.input.exec_op(at).or_else(|| self.input.canon[at].op());
                let bank = if miss && at == pc { 256 } else { 0 };
                let index = op.map_or(0, |op| op as usize) + bank;
                self.asm.imm(R11, (counters + index * 8) as u64);
                self.asm.count(R11, 0);
                at += instruction_len(self.input.canon, at).unwrap_or(stop - at);
            }
        }
        if self.input.stress {
            self.helper_args(pc, Some(pc + len));
            self.asm.call_far(Far::Step);
            self.asm.test(RAX);
            self.asm.jcc(Cond::Ne, self.to_leave);
        } else {
            self.quick_step(pc, stop);
        }
    }

    /// The generic run inline, as the arm64 backend's: the first instruction's quick-run
    /// handler called with the interpreter's registers (`pc` past the core word in r12,
    /// BASE, KBASE, the run's `stop` word as the table in r15, TH in rdi, `ins` in rsi); then
    /// the tier's registers come back from the activation frame, and `RUN_STOP` continues;
    /// anything else goes to the transfer or leaves the driver (`to_exited`).
    fn quick_step(&mut self, pc: usize, stop: usize) {
        self.asm.lea(HPC, KBASE, self.delta(pc) + 4);
        self.asm.lea(RAX, KBASE, self.delta(stop));
        let loops = self.input.code.loops();
        let header = pc <= 1
            || self.input.shape.returns[pc]
            || loops.contains(&(pc as u32))
            || (pc > 0 && loops.contains(&(pc as u32 - 1)));
        if header {
            self.asm.imm(HINS, u64::from(self.input.canon[pc].bits()));
            let canonical = self.input.canon[pc].op();
            self.asm
                .call_far(if canonical.is_some_and(quickened_family) {
                    Far::RunHeader
                } else {
                    Far::RunCanonical
                });
        } else {
            self.asm.call_far(Far::Run);
        }
        self.asm.cmpi(RAX, vm::jit_api::RUN_STOP);
        self.asm.jcc(Cond::Ne, self.to_exited);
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
        self.asm.jmp(self.pcs[stop]);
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
        self.asm.imm(R11, self.input.misses as u64);
        self.asm.lea(RDX, KBASE, self.delta(pc));
        self.asm.call_far(Far::Cold(Cold::IcMiss));
        self.asm.jmp(slow);
        self.asm.section = section;
        label
    }

    /// Where a taken jump from `pc` to `target` goes: the target, or for a backward jump a
    /// cold back edge before it.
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

    /// The completed backward jump from `latch` to `target` in the current section: the
    /// header's hot counter ticks, and when it trips or a poll is pending a cold call of
    /// [`super::service`] runs the trip and the poll; a trace anchored at the header runs
    /// from it; then the jump.
    fn back_edge(&mut self, latch: usize, target: usize) {
        let service = self.asm.label();
        if self.input.counters {
            let header = self.input.code.at(target as u32);
            let slot = (self.input.code.hot_slot(header) * 2) as i64;
            self.asm.ld(RCX, KBASE, K_HOT);
            // Stores `counter - 1` and trips when the counter was 1, as `tick_loop`.
            let counter = self.asm.m(RCX, slot);
            self.asm.e(|e| forms::sub_rm16_imm8(e, RegMem::Mem(counter), 1));
            self.asm.jcc(Cond::E, service);
        }
        self.asm.cmpm32(TH, TH_POLL, 0);
        self.asm.jcc(Cond::Ne, service);
        let header = self.asm.label();
        self.asm.bind(header);
        let leave = self.to_leave;
        let section = if self.input.loop_traces {
            let trace = self.asm.label();
            self.asm.lea(RDX, KBASE, self.delta(target));
            self.asm.ldb(RAX, RDX, 0);
            self.asm.cmpi32(RAX, u32::from(vm::jit_api::JLOOP));
            self.asm.jcc(Cond::E, trace);
            self.asm.jmp(self.pcs[target]);
            let section = core::mem::replace(&mut self.asm.section, Section::Cold);
            self.asm.bind(trace);
            // RDX still holds the header whose JLOOP byte we tested.
            self.asm.mov(RDI, SHARED);
            self.asm.mov(RSI, TH);
            self.asm.mov(RCX, BASE);
            self.asm.mov(R8, KBASE);
            self.asm.imm(R9, 0);
            self.asm.call_far(Far::EnterTrace);
            self.asm.test(RAX);
            self.asm.jcc(Cond::Ne, leave);
            self.asm.jmp(self.pcs[target]);
            section
        } else {
            // No trace engine: no anchor byte can appear at the header.
            self.asm.jmp(self.pcs[target]);
            core::mem::replace(&mut self.asm.section, Section::Cold)
        };
        self.asm.bind(service);
        self.helper_args(latch, Some(target));
        self.asm.call_far(Far::Service);
        self.asm.test(RAX);
        self.asm.jcc(Cond::Ne, leave);
        self.asm.jmp(header);
        self.asm.section = section;
    }

    /// The jump target of an instruction at `pc` whose displacement counts from the word
    /// after its `len` words; `None` outside the code.
    fn target(&self, pc: usize, len: usize, displacement: isize) -> Option<usize> {
        let target = (pc + len).checked_add_signed(displacement)?;
        (target < self.input.canon.len()).then_some(target)
    }

    /// `R[a] = <base>[d]` (BASE for `MOVE`, KBASE for `LOAD_CONST`).
    fn move_slot(&mut self, dest: usize, source: usize, base: Gpr) -> bool {
        if dest * 8 > MAX_SLOT_BYTES || source * 8 > MAX_SLOT_BYTES {
            return false;
        }
        self.asm.ld(RAX, base, source as i64 * 8);
        self.asm.st(RAX, BASE, dest as i64 * 8);
        self.cached = Cached::Value(dest);
        true
    }

    /// `R[dest] = bits`.
    fn store_bits(&mut self, dest: usize, bits: u64) -> bool {
        if dest * 8 > MAX_SLOT_BYTES {
            return false;
        }
        self.asm.imm(RAX, bits);
        self.asm.st(RAX, BASE, dest as i64 * 8);
        self.cached = Cached::Value(dest);
        true
    }

    /// `JMP`.
    fn jump(&mut self, pc: usize, len: usize, displacement: isize) -> bool {
        let Some(target) = self.target(pc, len, displacement) else {
            return false;
        };
        if target > pc {
            self.asm.jmp(self.pcs[target]);
        } else {
            self.back_edge(pc, target);
        }
        true
    }

    /// `BR_TRUE`/`BR_FALSE` (`on_true`).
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
        self.asm.ld(RAX, BASE, source as i64 * 8);
        self.truth(truthy, falsy, slow);
        true
    }

    /// Exact scalars and builtin containers decide here. Subclass truth hooks take `slow`.
    fn truth(&mut self, truthy: Label, falsy: Label, slow: Label) {
        self.asm.mov(RCX, RAX);
        self.asm
            .pooled(FALSE, |e, mem| e.alu_rm(Alu::Xor, X, RCX, mem));
        self.asm.jcc(Cond::E, falsy);
        self.asm.cmpi(RCX, 1);
        self.asm.jcc(Cond::E, truthy);
        self.asm.cmpi(RAX, NONE);
        self.asm.jcc(Cond::E, falsy);
        self.asm.tag(RDX, RAX);
        self.asm.cmpi(RDX, INT_HI);
        let not_int = self.asm.label();
        let float = self.asm.label();
        self.asm.jcc(Cond::B, float);
        self.asm.jcc(Cond::Ne, not_int);
        self.asm.shift(Shift::Shl, RAX, 17);
        self.asm.jcc(Cond::E, falsy);
        self.asm.jmp(truthy);
        self.asm.bind(not_int);
        // The exact bigint tag represents only non-immediate integers, never zero.
        for tag in [BIGINT_HI, FUNC_HI] {
            self.asm.cmpi(RDX, tag);
            self.asm.jcc(Cond::E, truthy);
        }
        self.asm.payload(RSI, RAX);
        for (tag, length) in [(LIST_HI, LIST_LEN), (TUPLE_HI, TUPLE_LEN), (STR_HI, STR_LENGTH), (DICT_HI, DICT_USED)] {
            let other = self.asm.label();
            self.asm.cmpi(RDX, tag);
            self.asm.jcc(Cond::Ne, other);
            if tag == DICT_HI {
                self.asm.ldb(RCX, RSI, DICT_MODE);
                self.asm.e(|e| e.test_ri(W, RCX, i32::from(objects::dict::MODE_INLINE | objects::dict::MODE_DETACHED)));
                self.asm.jcc(Cond::Ne, slow);
            }
            let length = self.asm.m(RSI, length);
            self.asm.e(|e| e.alu_mi(Alu::Cmp, X, length, 0));
            self.asm.jcc(Cond::E, falsy);
            self.asm.jmp(truthy);
            self.asm.bind(other);
        }
        self.asm.jmp(slow);
        self.asm.bind(float);
        // Drop only the sign bit: both zeros are false, every NaN is true in Python.
        self.asm.shift(Shift::Shl, RAX, 1);
        self.asm.jcc(Cond::E, falsy);
        self.asm.jmp(truthy);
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
        self.asm.ld(rd, base, index as i64 * 8);
        true
    }

    /// `BR_CMP_VV`/`BR_CMP_VK`: identity on any values, orderings on numbers (immediate ints
    /// exactly, any mix with a float in double precision), equality of strings it decides.
    fn branch_compare(&mut self, pc: usize, len: usize, ins: Ins, constant: bool) -> bool {
        let Some(flags) = CmpFlags::from_u8(ins.c() as u8) else {
            return false;
        };
        let displacement = self.input.canon[pc + 1].x_displacement();
        let Some(target) = self.target(pc, len, displacement) else {
            return false;
        };
        let (left, right) = compare_operands(ins, flags, constant);
        if !self.load(RAX, left) || !self.load(RCX, right) {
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
            || !self.load(RAX, left)
            || !self.load(RCX, right)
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
            let value = if left_dynamic { RAX } else { RCX };
            let (equal, unequal) = if (op == CmpOp::Eq) == sense { (taken, next) } else { (next, taken) };
            self.asm.alu(Alu::Cmp, RAX, RCX);
            self.asm.jcc(Cond::E, equal);
            self.asm.tag(RDX, value);
            self.asm.cmpi(RDX, HEAP_HI);
            self.asm.jcc(Cond::Ne, unequal);
            self.asm.mov(RSI, value);
            self.asm.mov(RDI, TH);
            self.asm.imm(RDX, u64::from(op == CmpOp::Ne));
            self.call_leaf(super::declines_none as *const ());
            self.asm.test(RAX);
            self.asm.jcc(Cond::E, slow);
            self.asm.jmp(unequal);
            return;
        }
        let cond = match op {
            CmpOp::Eq | CmpOp::Is => Cond::E,
            CmpOp::Ne | CmpOp::IsNot => Cond::Ne,
            CmpOp::Lt => Cond::L,
            CmpOp::Le => Cond::Le,
            CmpOp::Gt => Cond::G,
            CmpOp::Ge => Cond::Ge,
            CmpOp::In | CmpOp::NotIn => {
                self.compare_membership(op, sense, taken, slow);
                return;
            }
        };
        let cond = if sense { cond } else { cond.invert() };
        if !op.is_ordering() {
            self.asm.alu(Alu::Cmp, RAX, RCX);
            self.asm.jcc(cond, taken);
            return;
        }
        let scalar = self.asm.label();
        let section = core::mem::replace(&mut self.asm.section, Section::Cold);
        self.asm.bind(scalar);
        self.asm.mov(RDI, RAX);
        self.asm.mov(RSI, RCX);
        self.asm.imm(RDX, op as u64);
        self.call_leaf(super::compare_scalar as *const ());
        self.asm.cmpi(RAX, 2);
        self.asm.jcc(Cond::E, slow);
        self.asm.test(RAX);
        self.asm.jcc(if sense { Cond::Ne } else { Cond::E }, taken);
        self.asm.jmp(next);
        self.asm.section = section;
        let mixed = self.asm.label();
        self.asm.tag(RDX, RAX);
        let right_int = self.constant(right).is_some_and(Value::is_int);
        if !right_int {
            self.asm.tag(RSI, RCX);
        }
        self.asm.cmpi(RDX, INT_HI);
        self.asm.jcc(Cond::Ne, mixed);
        if !right_int {
            self.asm.cmpi(RSI, INT_HI);
            self.asm.jcc(Cond::Ne, mixed);
        }
        if !matches!(op, CmpOp::Eq | CmpOp::Ne) {
            self.asm.shift(Shift::Shl, RAX, 17);
            self.asm.shift(Shift::Shl, RCX, 17);
        }
        self.asm.alu(Alu::Cmp, RAX, RCX);
        self.asm.jcc(cond, taken);
        self.asm.jmp(next);
        self.asm.bind(mixed);
        if !right_int && matches!(op, CmpOp::Eq | CmpOp::Ne) {
            let on_equal = (op == CmpOp::Eq) == sense;
            let (equal, unequal) = if on_equal {
                (taken, next)
            } else {
                (next, taken)
            };
            self.string_equality(equal, unequal, scalar);
        }
        self.load_double(RAX, XMM0, scalar);
        self.load_double(RCX, XMM1, scalar);
        // `ucomisd` sets CF and ZF (and PF) on unordered operands: `<`/`<=` compare the
        // swapped operands with `a`/`ae`, which are false on NaN, as are `>`/`>=`; their
        // inversions (branch when false) are true on NaN.
        match op {
            CmpOp::Lt | CmpOp::Le => {
                self.asm.e(|e| e.ucomisd_rr(XMM1, XMM0));
                let holds = if op == CmpOp::Lt {
                    Cond::A
                } else {
                    Cond::Ae
                };
                self.asm
                    .jcc(if sense { holds } else { holds.invert() }, taken);
            }
            CmpOp::Gt | CmpOp::Ge => {
                self.asm.e(|e| e.ucomisd_rr(XMM0, XMM1));
                let holds = if op == CmpOp::Gt {
                    Cond::A
                } else {
                    Cond::Ae
                };
                self.asm
                    .jcc(if sense { holds } else { holds.invert() }, taken);
            }
            _ => {
                // Equal: ZF set and PF clear. Branch on equality, or on inequality (true
                // on NaN).
                self.asm.e(|e| e.ucomisd_rr(XMM0, XMM1));
                let on_equal = (op == CmpOp::Eq) == sense;
                if on_equal {
                    self.asm.jcc(Cond::P, next);
                    self.asm.jcc(Cond::E, taken);
                } else {
                    self.asm.jcc(Cond::P, taken);
                    self.asm.jcc(Cond::Ne, taken);
                }
            }
        }
    }

    /// Native JS truthiness. Only a boxed BigInt may need to inspect arbitrary digits.
    fn js_branch_truth(&mut self, pc: usize, len: usize, ins: Ins) -> bool {
        let displacement = self.input.canon[pc + 1].x_displacement();
        let Some(target) = self.target(pc, len, displacement) else {
            return false;
        };
        if !self.load(RAX, Operand::R(ins.a())) {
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

    /// `ToBoolean` of the value in RAX. The verifier supplies a live JS value.
    fn js_truth(&mut self, truthy: Label, falsy: Label) {
        self.asm.tag(RDX, RAX);
        self.asm.cmpi(RDX, INT_HI);
        let (float, nonnumber, string) = (self.asm.label(), self.asm.label(), self.asm.label());
        self.asm.jcc(Cond::B, float);
        self.asm.jcc(Cond::A, nonnumber);
        self.asm.shift(Shift::Shl, RAX, 17);
        self.asm.jcc(Cond::E, falsy);
        self.asm.jmp(truthy);
        self.asm.bind(float);
        self.asm.e(|e| e.movq_xr(XMM0, RAX));
        self.asm.e(|e| e.xorps_rr(XMM1, XMM1));
        // ZF is set for both ±0 and the unordered case (NaN).
        self.asm.e(|e| e.ucomisd_rr(XMM0, XMM1));
        self.asm.jcc(Cond::E, falsy);
        self.asm.jmp(truthy);
        let section = core::mem::replace(&mut self.asm.section, Section::Cold);
        self.asm.bind(nonnumber);
        self.asm.cmpi(RDX, STR_HI);
        self.asm.jcc(Cond::E, string);
        self.asm.cmpi(RDX, HEAP_HI);
        let object = self.asm.label();
        self.asm.jcc(Cond::A, truthy);
        self.asm.jcc(Cond::E, object);
        for value in [FALSE, NONE, UNDEFINED] {
            self.asm.cmpi(RAX, value);
            self.asm.jcc(Cond::E, falsy);
        }
        self.asm.jmp(truthy);
        self.asm.bind(object);
        self.asm.payload(RSI, RAX);
        self.asm.ldb(RDX, RSI, HDR_KIND);
        self.asm.cmpi32(RDX, ObjKind::BigInt as u32);
        self.asm.jcc(Cond::Ne, truthy);
        self.asm.mov(RDI, RAX);
        self.call_leaf(js::truthy as *const ());
        self.asm.test(RAX);
        self.asm.jcc(Cond::E, falsy);
        self.asm.jmp(truthy);
        self.asm.bind(string);
        self.asm.payload(RSI, RAX);
        let len = self.asm.m(RSI, STR_LENGTH);
        self.asm.e(|e| e.alu_mi(Alu::Cmp, X, len, 0));
        self.asm.jcc(Cond::E, falsy);
        self.asm.jmp(truthy);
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
        // Fast dual-entry when the variable operand is already in RAX as a proven immediate int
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
                self.asm.shift(Shift::Shl, RAX, 17);
                self.asm.cmpi(RAX, (int << 17) as u64);
                // Invert the loop-exit branch so taken loop iterations fall straight into the
                // inline back-edge poll and execute one taken jump instead of two.
                self.branch_to(js_cond(cmp_eff), labels, back);
                self.asm.bind(back);
                self.back_edge(pc, target);
                labels
            } else {
                let taken = self.pcs[target];
                let labels = if on_holds { (taken, next) } else { (next, taken) };
                self.asm.bind(fast_body);
                self.asm.shift(Shift::Shl, RAX, 17);
                self.asm.cmpi(RAX, (int << 17) as u64);
                self.branch_to(js_cond(cmp_eff), labels, next);
                labels
            };
            let other = match (strict, cmp_eff) {
                (true, JsCmp::Eq) => no,
                (true, _) => yes,
                _ => self.slow(pc, len),
            };
            let section = core::mem::replace(&mut self.asm.section, Section::Cold);
            self.asm.bind(self.pcs[pc]);
            self.asm.ld(RAX, BASE, slot as i64 * 8);
            self.asm.tag(RDX, RAX);
            self.asm.cmpi(RDX, INT_HI);
            self.asm.jcc(Cond::E, fast_body);
            self.load_double(RAX, XMM0, other);
            self.asm.pooled(k.double_bits(), |e, mem| e.movsd_rm(XMM1, mem));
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

    /// Compare the original boxed operands in RAX and RCX without executing coercion.
    fn js_compare(
        &mut self,
        (cmp, strict): (JsCmp, bool),
        (yes, no): (Label, Label),
        (left, right): (Operand, Operand),
        (pc, len): (usize, usize),
    ) {
        let (equal, unequal) = if cmp == JsCmp::Eq { (yes, no) } else { (no, yes) };
        if matches!(cmp, JsCmp::Eq | JsCmp::Ne)
            && let Some((variable, constant)) = [(RAX, right), (RCX, left)]
                .into_iter()
                .find_map(|(r, k)| {
                    let value = self.constant(k)?.to_bits();
                    matches!(value, NONE | UNDEFINED).then_some((r, value))
                })
        {
            // Optional chaining uses abstract nullish equality; neither case can coerce.
            self.asm.cmpi(variable, constant);
            self.asm.jcc(Cond::E, equal);
            if !strict {
                self.asm.cmpi(variable, if constant == NONE { UNDEFINED } else { NONE });
                self.asm.jcc(Cond::E, equal);
            }
            self.asm.jmp(unequal);
            return;
        }
        match (self.num_const(left), self.num_const(right)) {
            (None, Some(k)) => return self.js_compare_number(cmp, strict, (yes, no), (RAX, k), (pc, len)),
            (Some(k), None) => {
                return self.js_compare_number(cmp.swapped(), strict, (yes, no), (RCX, k), (pc, len));
            }
            _ => {}
        }
        if strict
            && let Some((variable, k, string)) = [(RAX, right), (RCX, left)].into_iter().find_map(|(r, k)| {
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
        self.int_pair(number);
        self.asm.shift(Shift::Shl, RAX, 17);
        self.asm.shift(Shift::Shl, RCX, 17);
        self.asm.alu(Alu::Cmp, RAX, RCX);
        self.branch_to(js_cond(cmp), (yes, no), self.pcs[pc + len]);
        // Floats, strings and the rest are out of line.
        let section = core::mem::replace(&mut self.asm.section, Section::Cold);
        self.asm.bind(number);
        self.load_double(RAX, XMM0, other);
        self.load_double(RCX, XMM1, other);
        self.double_compare(cmp, yes, no);
        // The strict cases below lay their string pair out of line themselves
        // (`string_equality`), so they start back in the hot section.
        self.asm.section = section;

        if strict {
            let leaf = self.asm.label();
            self.asm.bind(other);
            // Neither numeric representation can reach here paired with the same value.
            self.asm.alu(Alu::Cmp, RAX, RCX);
            self.asm.jcc(Cond::E, equal);
            self.asm.tag(RDX, RAX);
            self.asm.tag(RSI, RCX);
            self.asm.alu(Alu::Cmp, RDX, RSI);
            self.asm.jcc(Cond::Ne, unequal);
            self.string_equality(equal, unequal, leaf);
            self.asm.cmpi(RDX, BIGINT_HI);
            self.asm.jcc(Cond::E, leaf);
            self.asm.cmpi(RDX, HEAP_HI);
            self.asm.jcc(Cond::Ne, unequal);
            self.asm.payload(RDI, RAX);
            self.asm.ldb(RDX, RDI, HDR_KIND);
            self.asm.cmpi32(RDX, ObjKind::BigInt as u32);
            self.asm.jcc(Cond::Ne, unequal);
            self.asm.bind(leaf);
            self.asm.mov(RDI, RAX);
            self.asm.mov(RSI, RCX);
            self.call_leaf(js::strict_eq as *const ());
            self.asm.test(RAX);
            self.asm.jcc(Cond::Ne, equal);
            self.asm.jmp(unequal);
        }
    }

    /// Branches on `XMM0 <cmp> XMM1` (false orderings and equality, true inequality, when
    /// unordered).
    fn double_compare(&mut self, cmp: JsCmp, yes: Label, no: Label) {
        match cmp {
            JsCmp::Lt | JsCmp::Le => {
                self.asm.e(|e| e.ucomisd_rr(XMM1, XMM0));
                self.asm.jcc(if cmp == JsCmp::Lt { Cond::A } else { Cond::Ae }, yes);
            }
            JsCmp::Gt | JsCmp::Ge => {
                self.asm.e(|e| e.ucomisd_rr(XMM0, XMM1));
                self.asm.jcc(if cmp == JsCmp::Gt { Cond::A } else { Cond::Ae }, yes);
            }
            JsCmp::Eq | JsCmp::Ne => {
                self.asm.e(|e| e.ucomisd_rr(XMM0, XMM1));
                self.asm.jcc(Cond::P, if cmp == JsCmp::Eq { no } else { yes });
                self.asm.jcc(if cmp == JsCmp::Eq { Cond::E } else { Cond::Ne }, yes);
            }
        }
        self.asm.jmp(no);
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
        let section = if let NumK::Int(int) = k {
            let number = self.asm.label();
            self.asm.tag(RDX, var);
            self.asm.cmpi(RDX, INT_HI);
            self.asm.jcc(Cond::Ne, number);
            self.asm.shift(Shift::Shl, var, 17);
            self.asm.cmpi(var, (int << 17) as u64);
            self.branch_to(js_cond(cmp), (yes, no), self.pcs[pc + len]);
            let section = core::mem::replace(&mut self.asm.section, Section::Cold);
            self.asm.bind(number);
            Some(section)
        } else {
            None
        };
        self.load_double(var, XMM0, other);
        self.asm.pooled(k.double_bits(), |e, mem| e.movsd_rm(XMM1, mem));
        self.double_compare(cmp, yes, no);
        if let Some(section) = section {
            self.asm.section = section;
        }
    }

    /// Branches to `yes` on `cond`, else to `no`, without a jump to `fall`, the code that
    /// follows.
    fn branch_to(&mut self, cond: Cond, (yes, no): (Label, Label), fall: Label) {
        if no == fall {
            self.asm.jcc(cond, yes);
        } else if yes == fall {
            self.asm.jcc(cond.invert(), no);
        } else {
            self.asm.jcc(cond, yes);
            self.asm.jmp(no);
        }
    }

    /// Strict equality of the value in `var` with the string constant `k`: identity,
    /// another type, a different length, or a different computed hash decide inline; equal
    /// lengths of strings whose hashes cannot decide call [`js::strict_eq`]. RAX and RCX
    /// hold the operands.
    fn string_constant_equality(
        &mut self,
        var: Gpr,
        (k, string): (Value, Gc<Str>),
        (equal, unequal): (Label, Label),
    ) {
        let (length, hash) = (objects::string::len(string), objects::string::cached_hash(string));
        let leaf = self.asm.label();
        self.asm.cmpi(var, k.to_bits());
        self.asm.jcc(Cond::E, equal);
        self.asm.tag(RDX, var);
        self.asm.cmpi(RDX, STR_HI);
        self.asm.jcc(Cond::Ne, unequal);
        self.asm.payload(RDI, var);
        self.asm.ld(R9, RDI, STR_LENGTH);
        self.asm.cmpi(R9, length as u64);
        self.asm.jcc(Cond::Ne, unequal);
        if let Some(hash) = hash {
            self.asm.ld(R10, RDI, STR_HASH);
            self.asm.alui(Alu::Cmp, R10, -1);
            self.asm.jcc(Cond::E, leaf);
            self.asm.cmpi(R10, hash as u64);
            self.asm.jcc(Cond::Ne, unequal);
        }
        self.asm.bind(leaf);
        self.asm.mov(RDI, RAX);
        self.asm.mov(RSI, RCX);
        self.call_leaf(js::strict_eq as *const ());
        self.asm.test(RAX);
        self.asm.jcc(Cond::Ne, equal);
        self.asm.jmp(unequal);
    }

    /// Takes `slow` unless `reg` holds an immediate int; a constant operand `k` is known.
    fn int_check(&mut self, reg: Gpr, k: Option<NumK>, slow: Label) {
        if k.is_none() {
            self.asm.tag(RDX, reg);
            self.asm.cmpi(RDX, INT_HI);
            self.asm.jcc(Cond::Ne, slow);
        }
    }

    /// The int path of `JS_BINOP` `Add`/`Sub`/`Mul`, its variable operands checked (at most
    /// one operand an immediate-int constant): the result shifted left 17 (V4) in the
    /// returned register; overflow and a `-0` product go to `overflow`, with the operand
    /// registers clobbered.
    fn int_arith(&mut self, op: JsArith, consts: (Option<NumK>, Option<NumK>), overflow: Label) -> Gpr {
        let alu = if op == JsArith::Add { Alu::Add } else { Alu::Sub };
        let factor = |k: i64| i32::try_from(k).ok().filter(|&k| k != 0);
        match (op, consts) {
            (JsArith::Sub, (Some(NumK::Int(k)), None)) => {
                self.asm.imm(RAX, (k << 17) as u64);
                self.asm.shift(Shift::Shl, RCX, 17);
                self.asm.alu(Alu::Sub, RAX, RCX);
                self.asm.jcc(Cond::O, overflow);
                RAX
            }
            (JsArith::Add | JsArith::Sub, (None, Some(NumK::Int(k))) | (Some(NumK::Int(k)), None)) => {
                let var = if consts.0.is_none() { RAX } else { RCX };
                self.asm.shift(Shift::Shl, var, 17);
                self.alu_k(alu, var, (k << 17) as u64);
                self.asm.jcc(Cond::O, overflow);
                var
            }
            (JsArith::Mul, (None, Some(NumK::Int(k))) | (Some(NumK::Int(k)), None)) if factor(k).is_some() => {
                let var = if consts.0.is_none() { RAX } else { RCX };
                let k = factor(k).unwrap_or(1);
                self.asm.shift(Shift::Shl, var, 17);
                self.asm.e(|e| e.imul_rri(X, var, var, k));
                self.asm.jcc(Cond::O, overflow);
                if k < 0 {
                    // Zero times a negative factor is `-0`, a float.
                    self.asm.test(var);
                    self.asm.jcc(Cond::E, overflow);
                }
                var
            }
            (JsArith::Mul, _) => {
                // Both operands checked as ints: a constant factor of 0 or beyond 32 bits is
                // loaded like a variable.
                self.asm.shift(Shift::Shl, RAX, 17);
                self.asm.sext(R9, RCX);
                self.asm.mov(R10, RAX);
                self.asm.alu(Alu::Or, R10, R9);
                self.asm.e(|e| e.imul_rr(X, RAX, R9));
                self.asm.jcc(Cond::O, overflow);
                // A zero product with a negative factor is `-0`, a float.
                let nonzero = self.asm.label();
                self.asm.test(RAX);
                self.asm.jcc(Cond::Ne, nonzero);
                self.asm.test(R10);
                self.asm.jcc(Cond::S, overflow);
                self.asm.bind(nonzero);
                RAX
            }
            _ => {
                self.asm.shift(Shift::Shl, RAX, 17);
                self.asm.shift(Shift::Shl, RCX, 17);
                self.asm.alu(alu, RAX, RCX);
                self.asm.jcc(Cond::O, overflow);
                RAX
            }
        }
    }

    /// Boxes the int shifted left 17 in `reg` with the int tag in RDX (`shrd`).
    fn box_shifted(&mut self, reg: Gpr) {
        self.asm.e(|e| forms::shrd_rm64_r64_imm8(e, RegMem::Reg(reg), RDX, 17));
    }

    /// `R[dest] = RAX % k` for an immediate int dividend (else the shared leaf with `right`,
    /// the constant `k`, in RCX, then `slow`) and a nonzero immediate-int constant `k`. A
    /// zero remainder of a negative dividend is `-0`: the quotient's sign shows it. Leaves
    /// `RAX` = boxed int and `RDX` = `INT_HI` on hot fall-through.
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
        self.asm.tag(R10, RAX);
        self.asm.cmpi(R10, INT_HI);
        self.asm.jcc(Cond::Ne, leaf);
        self.asm.shift(Shift::Shl, RAX, 17);
        self.asm.shift(Shift::Sar, RAX, 17);
        self.asm.e(|e| e.cqo());
        self.asm.imm(R9, k as u64);
        self.asm.e(|e| e.idiv_r(X, R9));
        let boxed = self.asm.label();
        self.asm.test(RDX);
        self.asm.jcc(Cond::Ne, boxed);
        // A zero remainder: the dividend is `quotient * k`, negative when their signs
        // differ (a zero quotient is a zero dividend, `+0`).
        self.asm.test(RAX);
        self.asm.jcc(if k > 0 { Cond::S } else { Cond::G }, negative_zero);
        self.asm.bind(boxed);
        self.asm.shift(Shift::Shl, RDX, 17);
        self.asm.e(|e| forms::shrd_rm64_r64_imm8(e, RegMem::Reg(RDX), R10, 17));
        self.asm.mov(RAX, RDX);
        self.asm.mov(RDX, R10);
        self.asm.st(RAX, BASE, dest as i64 * 8);
        self.cached = Cached::Int(dest);
        let section = core::mem::replace(&mut self.asm.section, Section::Cold);
        self.asm.bind(negative_zero);
        self.asm.imm(RAX, (-0.0_f64).to_bits());
        self.asm.st(RAX, BASE, dest as i64 * 8);
        self.asm.jmp(self.pcs[pc + len]);
        // Floats and other values: RAX still holds the dividend.
        self.asm.bind(leaf);
        self.load(RCX, right);
        self.asm.mov(RDI, RAX);
        self.asm.mov(RSI, RCX);
        self.call_leaf(js::remainder as *const ());
        self.asm.cmpi(RAX, super::MISS);
        self.asm.jcc(Cond::E, slow);
        self.asm.st(RAX, BASE, dest as i64 * 8);
        self.asm.jmp(self.pcs[pc + len]);
        self.asm.section = section;
    }

    /// Loads the operands of a JS template into RAX and RCX, except a lone numeric constant
    /// that the template of `op` only uses as an immediate or pool operand
    /// ([`Self::js_compare_number`], [`Self::int_arith_const`], [`Self::load_number`]).
    fn load_js(&mut self, (left, right): (Operand, Operand), op: JsArith) -> bool {
        let (kl, kr) = (self.num_const(left), self.num_const(right));
        let lone = kl.is_some() != kr.is_some();
        for (rd, operand, k) in [(RAX, left, kl), (RCX, right, kr)] {
            let immediate = lone
                && match (op, k) {
                    (_, None) => false,
                    // A count, mask or divisor on the right is an immediate operand.
                    (JsArith::And | JsArith::Or | JsArith::Xor | JsArith::Shl | JsArith::Shr | JsArith::Ushr, Some(NumK::Int(_))) => {
                        rd == RCX
                    }
                    (JsArith::Mod, Some(NumK::Int(k))) => rd == RCX && k != 0,
                    (JsArith::Cmp(..) | JsArith::Add | JsArith::Sub | JsArith::Div, Some(_))
                    | (JsArith::Mul, Some(NumK::Double(_))) => true,
                    (JsArith::Mul, Some(NumK::Int(k))) => i32::try_from(k).is_ok_and(|k| k != 0),
                    _ => false,
                };
            if !immediate && !self.load(rd, operand) {
                return false;
            }
        }
        true
    }

    /// The call of the shared slow path `cold` for the instruction at `pc` (`len` words) with
    /// destination `dest`, its operands in place, then the continuation its status asks for:
    /// the next instruction, `slow`, or the interpreter after the instruction.
    fn shared_cold(&mut self, pc: usize, len: usize, dest: usize, cold: Cold, slow: Label) {
        self.asm.lea(R10, KBASE, self.delta(pc));
        self.asm.imm(R9, dest as u64 * 8);
        self.asm.call_far(Far::Cold(cold));
        self.asm.e(|e| e.test_rr(W, R11, R11));
        self.asm.jcc(Cond::E, self.pcs[pc + len]);
        self.asm.cmpi32(R11, 1);
        self.asm.jcc(Cond::E, slow);
        self.asm.lea(RAX, KBASE, self.delta(pc + len));
        self.asm.jmp(self.to_continue);
    }

    /// The cold path of a `JS_BINOP` whose operands in RAX and RCX are not both numbers:
    /// two `OBJ` operands go to [`js::bigint_binop`] with the instruction published (a JS
    /// `BigInt` result, a raise, or `slow` when they are no `BigInt`s); anything else, and any
    /// numeric constant operand, takes `slow`.
    fn bigint_stub(&mut self, pc: usize, len: usize, dest: usize, consts: (Option<NumK>, Option<NumK>), slow: Label) -> Label {
        if consts != (None, None) {
            return slow;
        }
        let op = self.input.canon[pc + 1].bits() & !compiler::opflags::JS_BINOP_K_LEFT;
        let label = self.asm.label();
        let section = core::mem::replace(&mut self.asm.section, Section::Cold);
        self.asm.bind(label);
        self.asm.imm(R8, u64::from(op));
        self.shared_cold(pc, len, dest, Cold::Bigint, slow);
        self.asm.section = section;
        label
    }

    /// `rd <op>= value` with a 32-bit immediate, else a pool operand.
    fn alu_k(&mut self, op: Alu, rd: Gpr, value: u64) {
        match i32::try_from(value as i64) {
            Ok(imm) => self.asm.alui(op, rd, imm),
            Err(_) => self.asm.pooled(value, |e, mem| e.alu_rm(op, X, rd, mem)),
        }
    }

    /// `double` = the number in `value`, or the constant `k` from the pool.
    fn load_number(&mut self, value: Gpr, k: Option<NumK>, double: Xmm, slow: Label) {
        match k {
            Some(k) => self.asm.pooled(k.double_bits(), |e, mem| e.movsd_rm(double, mem)),
            None => self.load_double(value, double, slow),
        }
    }

    /// Takes `slow` unless `rax` and `rcx` both hold immediate ints.
    fn int_pair(&mut self, slow: Label) {
        self.asm.tag(RDX, RAX);
        self.asm.cmpi(RDX, INT_HI);
        self.asm.jcc(Cond::Ne, slow);
        self.asm.tag(RSI, RCX);
        self.asm.cmpi(RSI, INT_HI);
        self.asm.jcc(Cond::Ne, slow);
    }

    /// `JS_BINOP` and `JS_BINOP_K`: immediate ints first, then native doubles, with the
    /// interpreter handling coercions and operators without templates.
    fn js_arith(&mut self, pc: usize, len: usize, ins: Ins, incoming: Cached) -> bool {
        let dest = ins.a();
        if let Some(operands) = super::plan::js_in_operands(ins, self.input.canon[pc + 1].bits()) {
            self.bind_here(pc);
            return self.js_in(pc, len, dest, operands);
        }
        let Some((op, (left, right))) = JsArith::of(ins, self.input.canon[pc + 1].bits()) else {
            return false;
        };
        if dest * 8 > MAX_SLOT_BYTES {
            return false;
        }
        let consts = (self.num_const(left), self.num_const(right));
        let doubles = matches!(consts, (Some(NumK::Double(_)), _) | (_, Some(NumK::Double(_))));
        // Dual-entry fast paths when a variable operand is already in RAX as a proven immediate
        // int with RDX = INT_HI from the immediately preceding hot instruction.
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
                    self.asm.mov(R10, RDX);
                    self.asm.shift(Shift::Shl, RAX, 17);
                    self.asm.shift(Shift::Sar, RAX, 17);
                    self.asm.e(|e| e.cqo());
                    self.asm.imm(R9, k as u64);
                    self.asm.e(|e| e.idiv_r(X, R9));
                    let boxed = self.asm.label();
                    self.asm.test(RDX);
                    self.asm.jcc(Cond::Ne, boxed);
                    self.asm.test(RAX);
                    self.asm.jcc(if k > 0 { Cond::S } else { Cond::G }, negative_zero);
                    self.asm.bind(boxed);
                    self.asm.shift(Shift::Shl, RDX, 17);
                    self.asm.e(|e| forms::shrd_rm64_r64_imm8(e, RegMem::Reg(RDX), R10, 17));
                    self.asm.mov(RAX, RDX);
                    self.asm.mov(RDX, R10);
                    self.asm.st(RAX, BASE, dest as i64 * 8);
                    self.cached = Cached::Int(dest);
                    let section = core::mem::replace(&mut self.asm.section, Section::Cold);
                    self.asm.bind(self.pcs[pc]);
                    self.asm.ld(RAX, BASE, slot as i64 * 8);
                    self.asm.tag(RDX, RAX);
                    self.asm.cmpi(RDX, INT_HI);
                    self.asm.jcc(Cond::E, fast_body);
                    self.asm.bind(leaf);
                    self.load(RCX, right);
                    self.asm.mov(RDI, RAX);
                    self.asm.mov(RSI, RCX);
                    self.call_leaf(js::remainder as *const ());
                    self.asm.cmpi(RAX, super::MISS);
                    self.asm.jcc(Cond::E, slow);
                    self.asm.st(RAX, BASE, dest as i64 * 8);
                    self.asm.jmp(self.pcs[pc + len]);
                    self.asm.bind(negative_zero);
                    self.asm.imm(RAX, (-0.0_f64).to_bits());
                    self.asm.st(RAX, BASE, dest as i64 * 8);
                    self.asm.jmp(self.pcs[pc + len]);
                    self.asm.section = section;
                    return true;
                }
            }
            JsArith::Add | JsArith::Sub | JsArith::Mul if !doubles => {
                if let (Operand::R(slot), (None, Some(NumK::Int(k)))) = (left, consts)
                    && (op != JsArith::Mul || i32::try_from(k).is_ok_and(|k| k != 0))
                    && incoming == Cached::Int(slot)
                    && slot * 8 <= MAX_SLOT_BYTES
                {
                    let slow = if op == JsArith::Add {
                        self.concat_slow(pc, len, dest, (left, right))
                    } else {
                        self.slow(pc, len)
                    };
                    let other = self.bigint_stub(pc, len, dest, consts, slow);
                    let (number, overflow, fast_body) =
                        (self.asm.label(), self.asm.label(), self.asm.label());
                    self.asm.bind(fast_body);
                    let result = self.int_arith(op, consts, overflow);
                    self.box_shifted(result);
                    self.asm.st(result, BASE, dest as i64 * 8);
                    self.cached = if result == RAX { Cached::Int(dest) } else { Cached::None };
                    let section = core::mem::replace(&mut self.asm.section, Section::Cold);
                    self.asm.bind(overflow);
                    self.load(RAX, left);
                    self.asm.jmp(number);
                    self.asm.bind(self.pcs[pc]);
                    self.asm.ld(RAX, BASE, slot as i64 * 8);
                    self.asm.tag(RDX, RAX);
                    self.asm.cmpi(RDX, INT_HI);
                    self.asm.jcc(Cond::E, fast_body);
                    self.asm.bind(number);
                    self.load_number(RAX, consts.0, XMM0, other);
                    self.load_number(RCX, consts.1, XMM1, other);
                    let sse = match op {
                        JsArith::Add => SseOp::Add,
                        JsArith::Sub => SseOp::Sub,
                        _ => SseOp::Mul,
                    };
                    self.asm.e(|e| e.sse_rr(sse, XMM0, XMM1));
                    self.asm.e(|e| e.movq_rx(RAX, XMM0));
                    self.asm.st(RAX, BASE, dest as i64 * 8);
                    self.asm.jmp(self.pcs[pc + len]);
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
                    let (number, overflow, fast_arith) =
                        (self.asm.label(), self.asm.label(), self.asm.label());
                    if incoming == Cached::Int(rs) {
                        self.asm.mov(RCX, RAX);
                        self.asm.ld(RAX, BASE, ls as i64 * 8);
                        self.int_check(RAX, None, number);
                    } else {
                        self.asm.ld(RCX, BASE, rs as i64 * 8);
                        self.int_check(RCX, None, number);
                    }
                    self.asm.bind(fast_arith);
                    let result = self.int_arith(op, consts, overflow);
                    self.box_shifted(result);
                    self.asm.st(result, BASE, dest as i64 * 8);
                    self.cached = if result == RAX { Cached::Int(dest) } else { Cached::None };
                    let section = core::mem::replace(&mut self.asm.section, Section::Cold);
                    self.asm.bind(overflow);
                    self.load(RAX, left);
                    self.load(RCX, right);
                    self.asm.jmp(number);
                    self.asm.bind(self.pcs[pc]);
                    self.asm.ld(RAX, BASE, ls as i64 * 8);
                    self.asm.ld(RCX, BASE, rs as i64 * 8);
                    self.int_check(RAX, None, number);
                    self.int_check(RCX, None, number);
                    self.asm.jmp(fast_arith);
                    self.asm.bind(number);
                    self.load_number(RAX, consts.0, XMM0, other);
                    self.load_number(RCX, consts.1, XMM1, other);
                    let sse = match op {
                        JsArith::Add => SseOp::Add,
                        JsArith::Sub => SseOp::Sub,
                        _ => SseOp::Mul,
                    };
                    self.asm.e(|e| e.sse_rr(sse, XMM0, XMM1));
                    self.asm.e(|e| e.movq_rx(RAX, XMM0));
                    self.asm.st(RAX, BASE, dest as i64 * 8);
                    self.asm.jmp(self.pcs[pc + len]);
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
                    let imm = k as i32;
                    match op {
                        JsArith::Or | JsArith::Xor if imm == 0 => {}
                        JsArith::And if imm == -1 => {}
                        JsArith::And => self.asm.e(|e| e.alu_ri(Alu::And, W, RAX, imm)),
                        JsArith::Or => self.asm.e(|e| e.alu_ri(Alu::Or, W, RAX, imm)),
                        JsArith::Xor => self.asm.e(|e| e.alu_ri(Alu::Xor, W, RAX, imm)),
                        JsArith::Shl => self.asm.e(|e| e.shift_ri(Shift::Shl, W, RAX, (k & 31) as u8)),
                        JsArith::Shr => self.asm.e(|e| e.shift_ri(Shift::Sar, W, RAX, (k & 31) as u8)),
                        _ => self.asm.e(|e| e.shift_ri(Shift::Shr, W, RAX, (k & 31) as u8)),
                    }
                    if op == JsArith::Ushr {
                        self.asm.int_tag(RAX);
                    } else {
                        self.asm.e(|e| e.movsxd_rr(RAX, RAX));
                        self.asm.shift(Shift::Shl, RAX, 17);
                        self.box_shifted(RAX);
                    }
                    self.asm.st(RAX, BASE, dest as i64 * 8);
                    self.cached = Cached::Int(dest);
                    let section = core::mem::replace(&mut self.asm.section, Section::Cold);
                    self.asm.bind(self.pcs[pc]);
                    self.asm.ld(RAX, BASE, slot as i64 * 8);
                    self.asm.tag(RDX, RAX);
                    self.asm.cmpi(RDX, INT_HI);
                    self.asm.jcc(Cond::E, fast_body);
                    self.asm.jmp(slow);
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
        match op {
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
                }
                self.asm.mov(RDI, RAX);
                self.asm.mov(RSI, RCX);
                self.call_leaf(js::remainder as *const ());
                self.asm.cmpi(RAX, super::MISS);
                self.asm.jcc(Cond::E, slow);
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
                let (number, overflow) = (self.asm.label(), self.asm.label());
                let section = int_path.then(|| {
                    self.int_check(RAX, consts.0, number);
                    self.int_check(RCX, consts.1, number);
                    // RDX holds the int tag of the checked variable operand(s).
                    let result = self.int_arith(op, consts, overflow);
                    self.box_shifted(result);
                    self.asm.st(result, BASE, dest as i64 * 8);
                    self.cached = if result == RAX { Cached::Int(dest) } else { Cached::None };
                    let section = core::mem::replace(&mut self.asm.section, Section::Cold);
                    // The int path consumed its operand registers.
                    self.asm.bind(overflow);
                    for (reg, operand, k) in [(RAX, left, consts.0), (RCX, right, consts.1)] {
                        if k.is_none() {
                            self.load(reg, operand);
                        }
                    }
                    section
                });
                self.asm.bind(number);
                self.load_number(RAX, consts.0, XMM0, other);
                self.load_number(RCX, consts.1, XMM1, other);
                let sse = match op {
                    JsArith::Add => SseOp::Add,
                    JsArith::Sub => SseOp::Sub,
                    JsArith::Mul => SseOp::Mul,
                    _ => SseOp::Div,
                };
                // Inputs have canonical NaN payloads; these four SSE operations produce
                // only canonical NaNs (propagated operand or the default invalid NaN).
                self.asm.e(|e| e.sse_rr(sse, XMM0, XMM1));
                self.asm.e(|e| e.movq_rx(RAX, XMM0));
                self.asm.st(RAX, BASE, dest as i64 * 8);
                if let Some(section) = section {
                    self.asm.jmp(self.pcs[pc + len]);
                    self.asm.section = section;
                }
                return true;
            }
            JsArith::And | JsArith::Or | JsArith::Xor | JsArith::Shl | JsArith::Shr
            | JsArith::Ushr => {
                let slow = self.slow(pc, len);
                if matches!(consts, (Some(NumK::Double(_)), _) | (_, Some(NumK::Double(_))) | (Some(_), Some(_))) {
                    return false;
                }
                let other = if op == JsArith::Ushr { slow } else { self.bigint_stub(pc, len, dest, consts, slow) };
                self.int_check(RAX, consts.0, other);
                self.int_check(RCX, consts.1, other);
                // The low dword is ToInt32, and the shift count is masked by the CPU.
                if let Some(NumK::Int(k)) = consts.1 {
                    // ToInt32 of an immediate int is its low 32 bits.
                    let imm = k as i32;
                    match op {
                        // `x | 0`, `x ^ 0` and `x & -1` are ToInt32 alone.
                        JsArith::Or | JsArith::Xor if imm == 0 => {}
                        JsArith::And if imm == -1 => {}
                        JsArith::And => self.asm.e(|e| e.alu_ri(Alu::And, W, RAX, imm)),
                        JsArith::Or => self.asm.e(|e| e.alu_ri(Alu::Or, W, RAX, imm)),
                        JsArith::Xor => self.asm.e(|e| e.alu_ri(Alu::Xor, W, RAX, imm)),
                        JsArith::Shl => self.asm.e(|e| e.shift_ri(Shift::Shl, W, RAX, (k & 31) as u8)),
                        JsArith::Shr => self.asm.e(|e| e.shift_ri(Shift::Sar, W, RAX, (k & 31) as u8)),
                        _ => self.asm.e(|e| e.shift_ri(Shift::Shr, W, RAX, (k & 31) as u8)),
                    }
                } else {
                    match op {
                        JsArith::And => self.asm.e(|e| e.alu_rr(Alu::And, W, RAX, RCX)),
                        JsArith::Or => self.asm.e(|e| e.alu_rr(Alu::Or, W, RAX, RCX)),
                        JsArith::Xor => self.asm.e(|e| e.alu_rr(Alu::Xor, W, RAX, RCX)),
                        JsArith::Shl => self.asm.e(|e| e.shift_cl(Shift::Shl, W, RAX)),
                        JsArith::Shr => self.asm.e(|e| e.shift_cl(Shift::Sar, W, RAX)),
                        _ => self.asm.e(|e| e.shift_cl(Shift::Shr, W, RAX)),
                    }
                }
                if op == JsArith::Ushr {
                    self.asm.int_tag(RAX);
                } else {
                    // The int32 result, boxed with the checked variable's int tag in RDX.
                    self.asm.e(|e| e.movsxd_rr(RAX, RAX));
                    self.asm.shift(Shift::Shl, RAX, 17);
                    self.box_shifted(RAX);
                }
                self.cached = Cached::Int(dest);
            }
        }
        self.asm.st(RAX, BASE, dest as i64 * 8);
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
        if dest * 8 > MAX_SLOT_BYTES || !self.load(RCX, key) || !self.load(RDX, object) {
            return false;
        }
        let slow = self.slow(pc, len);
        let [leaf, own, proto, yes, no, store, array] = [(); 7].map(|()| self.asm.label());
        self.asm.tag(RAX, RDX);
        self.asm.cmpi(RAX, DICT_HI);
        self.asm.jcc(Cond::Ne, array);
        self.asm.tag(RAX, RCX);
        self.asm.cmpi(RAX, STR_HI);
        self.asm.jcc(Cond::Ne, slow);
        self.asm.payload(RAX, RCX);
        self.asm.ld(R8, RAX, STR_HASH);
        self.asm.cmpi(R8, u64::MAX);
        self.asm.jcc(Cond::E, leaf);
        self.asm.payload(R9, RDX);
        self.asm.ldb(RAX, R9, DICT_MODE);
        self.asm.e(|e| e.test_ri(W, RAX, i32::from(MODE_METADATA)));
        self.asm.jcc(Cond::Ne, leaf);
        self.asm.alui(Alu::And, RAX, i32::from(MODE_INLINE | MODE_DETACHED));
        self.asm.cmpi32(RAX, u32::from(MODE_INLINE));
        self.asm.jcc(Cond::Ne, own);
        // A literal's keys are its frozen template's.
        self.asm.ld(R9, R9, TABLE_BASE);
        self.asm.payload(R9, R9);
        self.asm.bind(own);
        self.asm.js_str_probe(yes, proto, leaf);
        // The global object can also have names not loaded yet.
        self.asm.bind(proto);
        self.asm.cmpm(RDX, SHARED, SHARED_JS_IN + 8);
        self.asm.jcc(Cond::E, leaf);
        self.asm.ld(R9, SHARED, SHARED_JS_IN);
        self.asm.test(R9);
        self.asm.jcc(Cond::E, leaf);
        self.asm.js_str_probe(yes, no, leaf);
        // A dense own slot is present regardless of any prototype overrides.
        self.asm.bind(array);
        self.asm.guard_js_array_index(false, slow);
        self.asm.bind(yes);
        self.asm.imm(RAX, TRUE);
        self.asm.jmp(store);
        self.asm.bind(no);
        self.asm.imm(RAX, FALSE);
        self.asm.jmp(store);
        self.asm.bind(leaf);
        self.asm.mov(RDI, TH);
        self.asm.mov(RSI, RCX);
        self.asm.mov(RCX, SHARED);
        self.call_leaf(js::has_in as *const ());
        self.asm.cmpi(RAX, super::MISS);
        self.asm.jcc(Cond::E, slow);
        self.asm.bind(store);
        self.asm.st(RAX, BASE, dest as i64 * 8);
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
        let loaded = self.load(RSI, left) && self.load(RDX, right);
        debug_assert!(loaded, "js_arith loaded both operands");
        self.shared_cold(pc, len, dest, Cold::Concat, slow);
        self.asm.section = section;
        label
    }

    fn bool_result(&mut self, dest: usize, emit: impl FnOnce(&mut Self, Label, Label)) {
        let (yes, no, store) = (self.asm.label(), self.asm.label(), self.asm.label());
        emit(self, yes, no);
        self.asm.bind(yes);
        self.asm.imm(RAX, TRUE);
        self.asm.jmp(store);
        self.asm.bind(no);
        self.asm.imm(RAX, FALSE);
        self.asm.bind(store);
        self.asm.st(RAX, BASE, dest as i64 * 8);
    }

    /// `SLOPPY_THIS` updates its source slot only when it needs conversion. The common
    /// `List`/`Dict` tags share one high halfword, so no complete load or store is needed.
    fn sloppy_this(&mut self, pc: usize, len: usize, slot: usize) {
        let slow = self.slow(pc, len);
        let (other, generic, done) = (self.asm.label(), self.asm.label(), self.pcs[pc + len]);
        let tag = self.asm.m(BASE, slot as i64 * 8 + 6);
        self.asm.e(|e| forms::cmp_rm16_imm16(e, RegMem::Mem(tag), (LIST_HI >> 1) as u16));
        self.asm.jcc(Cond::Ne, other);

        let section = core::mem::replace(&mut self.asm.section, Section::Cold);
        self.asm.bind(other);
        self.asm.ld(RAX, BASE, slot as i64 * 8);
        self.asm.tag(RDX, RAX);
        self.asm.cmpi(RDX, STR_HI);
        self.asm.jcc(Cond::Be, generic);
        self.asm.cmpi(RDX, BIGINT_HI);
        self.asm.jcc(Cond::Ne, done);
        self.asm.jmp(slow);

        self.asm.bind(generic);
        self.asm.cmpi(RDX, HEAP_HI);
        self.asm.jcc(Cond::Ne, slow);
        self.asm.payload(RAX, RAX);
        self.asm.ldb(RDX, RAX, abi::GcHeader::KIND_OFFSET as i64);
        self.asm.cmpi32(RDX, abi::ObjKind::BigInt as u32);
        self.asm.jcc(Cond::E, slow);
        self.asm.cmpi32(RDX, abi::ObjKind::Native as u32);
        self.asm.jcc(Cond::Ne, done);
        self.asm.jmp(slow);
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
            let (fast_body, other, overflow) =
                (self.asm.label(), self.asm.label(), self.asm.label());
            self.asm.bind(fast_body);
            self.asm.shift(Shift::Shl, RAX, 17);
            self.asm.alui(if inc { Alu::Add } else { Alu::Sub }, RAX, 1 << 17);
            self.asm.jcc(Cond::O, overflow);
            self.box_shifted(RAX);
            self.asm.st(RAX, BASE, ins.a() as i64 * 8);
            self.cached = Cached::Int(ins.a());
            let section = core::mem::replace(&mut self.asm.section, Section::Cold);
            self.asm.bind(self.pcs[pc]);
            self.asm.ld(RAX, BASE, ins.b() as i64 * 8);
            self.asm.tag(RDX, RAX);
            self.asm.cmpi(RDX, INT_HI);
            self.asm.jcc(Cond::E, fast_body);
            self.asm.jmp(other);
            self.asm.bind(overflow);
            self.load(RAX, Operand::R(ins.b()));
            self.asm.bind(other);
            self.asm.mov(RDI, RAX);
            self.call_leaf(leaf);
            self.asm.cmpi(RAX, super::MISS);
            self.asm.jcc(Cond::E, slow);
            self.asm.st(RAX, BASE, ins.a() as i64 * 8);
            self.asm.jmp(self.pcs[pc + len]);
            self.asm.section = section;
            return true;
        }
        self.bind_here(pc);
        if op == compiler::opflags::JS_UNARY_SLOPPY_THIS {
            self.sloppy_this(pc, len, ins.b());
            return true;
        }
        if !self.load(RAX, Operand::R(ins.b())) {
            return false;
        }
        if matches!(op, JS_UNARY_BOOL | JS_UNARY_NOT) {
            self.bool_result(ins.a(), |this, yes, no| {
                let (truthy, falsy) = if op == JS_UNARY_BOOL { (yes, no) } else { (no, yes) };
                this.js_truth(truthy, falsy);
            });
        } else {
            if op == compiler::opflags::JS_UNARY_TYPEOF {
                let (cold, done, index) = (self.asm.label(), self.asm.label(), self.asm.label());
                self.asm.imm(RCX, 0);
                self.asm.cmpi(RAX, Value::TAGGED_MIN);
                self.asm.jcc(Cond::B, index);
                self.asm.tag(RCX, RAX);
                self.asm.alui(Alu::And, RCX, 15);
                self.asm.bind(index);
                let at = self.asm.mi(SHARED, RCX, Scale::S8, core::mem::offset_of!(Shared, typeof_words) as i64);
                self.asm.e(|e| e.mov_rm(X, RDX, at));
                self.asm.test(RDX);
                self.asm.jcc(Cond::E, cold);
                self.asm.bind(done);
                self.asm.st(RDX, BASE, ins.a() as i64 * 8);
                let slow = self.slow(pc, len);
                let section = core::mem::replace(&mut self.asm.section, Section::Cold);
                self.asm.bind(cold);
                self.asm.mov(RDI, RAX);
                self.asm.mov(RSI, TH);
                self.asm.mov(RDX, SHARED);
                self.call_leaf(js::typeof_value as *const ());
                self.asm.cmpi(RAX, super::MISS);
                self.asm.jcc(Cond::E, slow);
                self.asm.mov(RDX, RAX);
                self.asm.jmp(done);
                self.asm.section = section;
                return true;
            }
            let leaf = if op == compiler::opflags::JS_UNARY_TOSTRING {
                // A string is itself; an int's digits are a published call; the rest take
                // the generic step.
                let (slow, digits) = (self.slow(pc, len), self.asm.label());
                self.asm.tag(RDX, RAX);
                self.asm.cmpi(RDX, STR_HI);
                self.asm.jcc(Cond::Ne, digits);
                self.asm.st(RAX, BASE, ins.a() as i64 * 8);
                let section = core::mem::replace(&mut self.asm.section, Section::Cold);
                self.asm.bind(digits);
                self.asm.cmpi(RDX, INT_HI);
                self.asm.jcc(Cond::Ne, slow);
                let helper: unsafe extern "C" fn(*mut Thread, Value) -> u64 = js::int_to_string;
                self.call_published(pc, len, helper as usize, &[Arg::Reg(RAX)], Some(ins.a()), true);
                self.asm.jmp(self.pcs[pc + len]);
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
                let (other, overflow) = (self.asm.label(), self.asm.label());
                self.asm.tag(RDX, RAX);
                self.asm.cmpi(RDX, INT_HI);
                self.asm.jcc(Cond::Ne, other);
                self.asm.shift(Shift::Shl, RAX, 17);
                self.asm.alui(if inc { Alu::Add } else { Alu::Sub }, RAX, 1 << 17);
                self.asm.jcc(Cond::O, overflow);
                self.box_shifted(RAX);
                self.asm.st(RAX, BASE, ins.a() as i64 * 8);
                self.cached = Cached::Int(ins.a());
                let section = core::mem::replace(&mut self.asm.section, Section::Cold);
                self.asm.bind(overflow);
                self.load(RAX, Operand::R(ins.b()));
                self.asm.bind(other);
                Some(section)
            } else {
                None
            };
            self.asm.mov(RDI, RAX);
            self.call_leaf(leaf);
            self.asm.cmpi(RAX, super::MISS);
            self.asm.jcc(Cond::E, slow);
            self.asm.st(RAX, BASE, ins.a() as i64 * 8);
            if let Some(section) = section {
                self.asm.jmp(self.pcs[pc + len]);
                self.asm.section = section;
            }
        }
        true
    }

    /// A live property or element IC decides without publishing the frame. The cold path
    /// runs the original instruction, including any prototype lookup or coercion.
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
            self.asm.st(R9, BASE, ins.a() as i64 * 8);
            if method { self.asm.st(RAX, BASE, (ins.a() as i64 + 2) * 8); }
            return true;
        }
        let Some(plan) = AccessPlan::of(self.input, pc, ins, op) else {
            return false;
        };
        if plan.dest.is_some_and(|slot| slot * 8 > MAX_SLOT_BYTES)
            || !self.load(RDX, Operand::R(ins.b()))
        {
            return false;
        }
        match plan.arg {
            Some(AccessArg::Slot(slot)) => {
                if !self.load(RCX, Operand::R(slot)) {
                    return false;
                }
            }
            Some(AccessArg::Address(slot)) => {
                if slot * 8 > MAX_SLOT_BYTES {
                    return false;
                }
                self.asm.lea(RCX, BASE, slot as i64 * 8);
            }
            None => {}
        }
        if plan.value.is_some_and(|slot| !self.load(R8, Operand::R(slot))) {
            return false;
        }
        let slow = self.slow(pc, len);
        let hint = InlineJs::of(self.input, pc, ins, op);
        // Only the shared-table probe reads the site on a hit; the others load it on a miss.
        let site_first = hint.is_none_or(|hint| matches!(hint, InlineJs::Table));
        if site_first { self.asm.imm(RSI, plan.site as u64); }
        let mut section = None;
        if let Some(hint) = hint {
            let (miss, hit) = (self.asm.label(), self.asm.label());
            match hint {
                InlineJs::Dense => self.asm.js_array_slot(op == Op::JS_SET_ELEM, miss),
                InlineJs::TypedNumber(hint) => self.js_typed_number(hint, op == Op::JS_SET_ELEM, miss),
                InlineJs::TypedMember(member) => self.js_typed_member(member, op == Op::JS_LOAD_METHOD, miss),
                InlineJs::ArrayMember(member) => self.js_array_member(member, op == Op::JS_LOAD_METHOD, miss),
                InlineJs::Length(array) => {
                    self.asm.exact_payload(R9, RDX, if array { LIST_HI } else { STR_HI }, miss);
                    if array {
                        self.asm.ld(RAX, R9, LIST_LEN);
                    } else {
                        // A string with an astral code point counts it twice.
                        self.asm.cmpm32(R9, STR_UTF16_BACK, 0);
                        self.asm.jcc(Cond::Ne, miss);
                        self.asm.ld(RAX, R9, STR_LENGTH);
                    }
                    // A length is far below 2**46: the immediate int's tag on top.
                    self.asm.int_tag(RAX);
                }
                InlineJs::StringIndex => {
                    // `string::char_at` of a one-byte string; a negative index is out of
                    // range as an unsigned payload.
                    self.asm.tag(RAX, RDX);
                    self.asm.cmpi(RAX, STR_HI);
                    self.asm.jcc(Cond::Ne, miss);
                    self.asm.payload(R9, RDX);
                    self.one_byte_wide(R9, RAX, miss);
                    self.asm.index_payload(RAX, RCX);
                    self.asm.cmpm(RAX, R9, STR_LENGTH);
                    self.asm.jcc(Cond::Ae, miss);
                    let byte = self.asm.mi(R9, RAX, Scale::S1, STR_DATA);
                    self.asm.e(|e| e.movzx_rm(W, R10, Ext::Byte, byte));
                    self.latin1(R10, RAX, miss);
                }
                InlineJs::Literal(hint) => {
                    self.asm.js_literal_entry(RDX, RCX, hint, miss);
                    self.asm.ldb(RAX, R9, DICT_MODE);
                    self.asm.js_values_base(R10, RAX, u32::from(objects::dict::MODE_BUFFERED_VALUES));
                    let at = self.asm.mi(R10, RDI, Scale::S1, 0);
                    if op == Op::JS_SET_ELEM {
                        self.asm.guard_element_store(R9, R8, miss);
                        self.asm.tag(RAX, R8);
                        self.asm.cmpi(RAX, HEAP_HI);
                        self.asm.jcc(Cond::E, miss);
                        self.asm.e(|e| e.mov_mr(X, at, R8));
                    } else {
                        self.asm.e(|e| e.mov_rm(X, RAX, at));
                    }
                }
                InlineJs::Shape(shape, index) => {
                    self.asm.exact_payload(R9, RDX, DICT_HI, miss);
                    self.asm.ldh(RAX, R9, DICT_SHAPE);
                    self.asm.alui(Alu::And, RAX, STRING_SHAPE_MASK as i32);
                    self.asm.cmpi32(RAX, u32::from(shape));
                    self.asm.jcc(Cond::Ne, miss);
                    let (base, offset) = if u32::from(shape) & EXTERNAL_VALUES != 0 {
                        self.asm.ld(R10, R9, DICT_VALUES);
                        (R10, 0)
                    } else { (R9, DICT_VALUES) };
                    let at = offset + i64::from(index) * 8;
                    if op == Op::JS_SET_PROP {
                        self.asm.guard_element_store(R9, RCX, miss);
                        self.asm.tag(RAX, RCX);
                        self.asm.cmpi(RAX, HEAP_HI);
                        self.asm.jcc(Cond::E, miss);
                        self.asm.st(RCX, base, at);
                    } else {
                        self.asm.ld(RAX, base, at);
                        if op == Op::JS_LOAD_METHOD { self.asm.js_method_window(miss); }
                    }
                }
                InlineJs::Table => {
                    self.asm.tag(RAX, RDX);
                    self.asm.cmpi(RAX, DICT_HI);
                    self.asm.jcc(Cond::Ne, miss);
                    self.asm.payload(R9, RDX);
                    if op == Op::JS_LOAD_METHOD {
                        // The site's guard is a dict's only while it has no holder slot.
                        self.asm.ld(R8, RSI, JS_SLOT_IC);
                        self.asm.ld(R10, R8, ATTR_TYPE_ADDR);
                        self.asm.test(R10);
                        self.asm.jcc(Cond::Ne, miss);
                        // The load uses `rcx`, the receiver slot's address that the window
                        // and the helper both need.
                        let (window, lost) = (self.asm.label(), self.asm.label());
                        let receiver = (ins.a() as i64 + 2) * 8;
                        self.asm.js_shared_load(lost, Some(window));
                        self.asm.bind(lost);
                        self.asm.lea(RCX, BASE, receiver);
                        self.asm.jmp(miss);
                        self.asm.bind(window);
                        self.asm.lea(RCX, BASE, receiver);
                        self.asm.js_method_window(miss);
                    } else {
                        self.asm.js_shared_load(miss, Some(hit));
                    }
                }
                InlineJs::Prototype(method) => {
                    self.asm.tag(RAX, RDX);
                    self.asm.cmpi(RAX, if method.array { LIST_HI } else { STR_HI });
                    self.asm.jcc(Cond::Ne, miss);
                    if method.array {
                        // An array's own properties or `[[Prototype]]` override precede the
                        // prototype.
                        self.asm.payload(R9, RDX);
                        self.asm.testm32(R9, HDR_AUX, objects::list::JS_PROPERTIES);
                        self.asm.jcc(Cond::Ne, miss);
                    }
                    // The prototype's keys version pins the method's slot.
                    self.asm.imm(R9, method.holder as u64);
                    self.asm.cmpm32(R9, DICT_KEYS_VERSION, method.keys);
                    self.asm.jcc(Cond::Ne, miss);
                    self.asm.imm(R9, method.slot as u64);
                    self.asm.ld(RAX, R9, 0);
                    // A native method of the compiled type and definition, whose definition
                    // decides the receiver.
                    self.asm.tag(R9, RAX);
                    self.asm.cmpi(R9, HEAP_HI);
                    self.asm.jcc(Cond::Ne, miss);
                    self.asm.payload(R9, RAX);
                    self.asm.ld(R8, R9, HDR_TY);
                    self.asm.cmpi(R8, method.method_type as u64);
                    self.asm.jcc(Cond::Ne, miss);
                    self.asm.ld(R8, R9, NATIVE_DEF);
                    self.asm.cmpi(R8, method.def as u64);
                    self.asm.jcc(Cond::Ne, miss);
                    if method.binds {
                        self.asm.st(RDX, RCX, 0);
                    } else {
                        self.asm.imm(R8, NO_SELF);
                        self.asm.st(R8, RCX, 0);
                    }
                }
            }
            self.asm.bind(hit);
            if let Some(dest) = plan.dest { self.asm.st(RAX, BASE, dest as i64 * 8); }
            // The hit falls through to the next instruction, compiled right after.
            section = Some(core::mem::replace(&mut self.asm.section, Section::Cold));
            self.asm.bind(miss);
            if !site_first { self.asm.imm(RSI, plan.site as u64); }
        }
        self.asm.mov(RDI, TH);
        if let Some(slot) = js::Slot::of(op) {
            self.asm.call_far(Far::JsSlot(slot));
        } else {
            self.call_leaf(plan.helper);
        }
        self.asm.cmpi(RAX, super::MISS);
        self.asm.jcc(Cond::E, slow);
        if let Some(dest) = plan.dest {
            self.asm.st(RAX, BASE, dest as i64 * 8);
        }
        if let Some(section) = section {
            self.asm.jmp(self.pcs[pc + len]);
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
            self.asm.jmp(done);
            self.asm.section = Section::Cold;
            self.asm.bind(slow);
        }
        let use_leaf = inline.is_some() || template.is_some();
        if use_leaf {
            let (items, n) = if let Some(template) = template {
                self.load(RSI, template);
                (RDX, RCX)
            } else {
                (RSI, RDX)
            };
            self.asm.mov(RDI, TH);
            self.asm.lea(items, BASE, first as i64 * 8);
            self.asm.imm(n, count as u64);
            self.call_leaf(leaf);
            let alloc = self.asm.label();
            self.asm.cmpi(RAX, super::MISS);
            self.asm.jcc(Cond::E, alloc);
            self.asm.st(RAX, BASE, dest as i64 * 8);
            if inline.is_some() {
                self.asm.jmp(done);
            }
            self.asm.section = Section::Cold;
            self.asm.bind(alloc);
        }
        if let Some(template) = template {
            self.load(RAX, template);
        }
        let args = [Arg::Reg(RAX), Arg::Slot(first), Arg::Imm(count as u64)];
        self.call_published(pc, len, helper.addr(), &args[usize::from(template.is_none())..], Some(dest), true);
        if use_leaf {
            self.asm.jmp(done);
            self.asm.section = section;
        }
        true
    }

    /// `R[dest]` = a new literal of `plan` holding the `count` values at `R[first]`, taken
    /// from its size-class cursor; a value that may be a lazy import (any `OBJ`) or an empty
    /// contiguous grant goes to `leaf` before anything is written.
    fn inline_literal(&mut self, plan: LiteralAlloc, (dest, first, count): (usize, usize, usize), leaf: Label) {
        for index in 0..count {
            self.asm.ld(RDX, BASE, (first + index) as i64 * 8);
            self.asm.shift(Shift::Shr, RDX, 47);
            self.asm.cmpi(RDX, HEAP_HI);
            self.asm.jcc(Cond::E, leaf);
        }
        self.asm.imm(R11, plan.cursor);
        self.asm.ld(RAX, R11, gc::Cursor::TOP_OFFSET as i64);
        self.asm.cmpm(RAX, R11, gc::Cursor::LIMIT_OFFSET as i64);
        self.asm.jcc(Cond::Ae, leaf);
        self.asm.lea(RDX, RAX, plan.bytes as i64);
        self.asm.st(RDX, R11, gc::Cursor::TOP_OFFSET as i64);
        for (index, (word, relative)) in plan.words().enumerate() {
            let offset = index as i64 * 8;
            if relative {
                self.asm.lea(RDX, RAX, word as i64);
                self.asm.st(RDX, RAX, offset);
            } else if let Ok(imm) = i32::try_from(word as i64) {
                let at = self.asm.m(RAX, offset);
                self.asm.e(|e| e.mov_mi(X, at, imm));
            } else {
                self.asm.imm(RDX, word);
                self.asm.st(RDX, RAX, offset);
            }
        }
        for index in 0..count {
            self.asm.ld(RDX, BASE, (first + index) as i64 * 8);
            self.asm.st(RDX, RAX, (plan.payload.items_offset() + 8 * index) as i64);
        }
        self.asm.pooled(plan.tag, |e, mem| e.alu_rm(Alu::Or, X, RAX, mem));
        self.asm.st(RAX, BASE, dest as i64 * 8);
    }

    fn call_leaf(&mut self, helper: *const ()) {
        self.asm.imm(R11, helper.addr() as u64);
        self.asm.e(|e| e.call_r(R11));
    }

    /// `BR_CMP` with `in`/`not in` (`op`) through [`membership`] (no allocation, no Python, so
    /// nothing is published); anything it does not settle takes the generic step.
    fn compare_membership(&mut self, op: CmpOp, sense: bool, taken: Label, slow: Label) {
        self.asm.mov(RSI, RAX);
        self.asm.mov(RDX, RCX);
        self.asm.mov(RDI, TH);
        let probe: unsafe extern "C" fn(*mut Thread, Value, Value) -> u64 = membership;
        self.asm.imm(R11, (probe as usize) as u64);
        self.asm.e(|e| e.call_r(R11));
        self.asm.cmpi(RAX, 2);
        self.asm.jcc(Cond::E, slow);
        let on_found = (op == CmpOp::In) == sense;
        self.asm.test(RAX);
        self.asm
            .jcc(if on_found { Cond::Ne } else { Cond::E }, taken);
    }

    /// `rax == rcx` for two exact strings (tags in `rdx`/`rsi`), as the interpreter's
    /// `quick_string_equality`; other string pairs take `slow`. Falls through, with `rax`,
    /// `rcx` kept, unless both are exact strings.
    fn string_equality(&mut self, equal: Label, unequal: Label, slow: Label) {
        let (strings, other) = (self.asm.label(), self.asm.label());
        self.asm.cmpi(RDX, STR_HI);
        self.asm.jcc(Cond::Ne, other);
        self.asm.cmpi(RSI, STR_HI);
        self.asm.jcc(Cond::E, strings);
        self.asm.bind(other);
        let section = core::mem::replace(&mut self.asm.section, Section::Cold);
        self.asm.bind(strings);
        self.asm.alu(Alu::Cmp, RAX, RCX);
        self.asm.jcc(Cond::E, equal);
        self.asm.payload(RDI, RAX);
        self.asm.payload(R8, RCX);
        self.asm.ld(R9, RDI, STR_LENGTH);
        self.asm.cmpm(R9, R8, STR_LENGTH);
        self.asm.jcc(Cond::Ne, unequal);
        let hashed = self.asm.label();
        self.asm.cmpi(R9, 1);
        self.asm.jcc(Cond::Ne, hashed);
        // One code unit each: inline and one byte wide compare the byte.
        for string in [RDI, R8] {
            self.one_byte_wide(string, R10, slow);
        }
        self.asm.ldb(R10, RDI, STR_DATA);
        self.asm.ldb(R11, R8, STR_DATA);
        self.asm.e(|e| e.alu_rr(Alu::Cmp, W, R10, R11));
        self.asm.jcc(Cond::E, equal);
        self.asm.jmp(unequal);
        // Longer strings: two computed hashes that differ make them unequal.
        self.asm.bind(hashed);
        self.asm.ld(R10, RDI, STR_HASH);
        self.asm.ld(R11, R8, STR_HASH);
        self.asm.alui(Alu::Cmp, R10, -1);
        self.asm.jcc(Cond::E, slow);
        self.asm.alui(Alu::Cmp, R11, -1);
        self.asm.jcc(Cond::E, slow);
        self.asm.alu(Alu::Cmp, R10, R11);
        self.asm.jcc(Cond::Ne, unequal);
        self.asm.jmp(slow);
        self.asm.section = section;
    }

    /// Branches to `slow` unless the exact str at `string` is inline (no append-buffer
    /// prefix) and one byte wide (width bits 0 or 1); clobbers `scratch`.
    fn one_byte_wide(&mut self, string: Gpr, scratch: Gpr, slow: Label) {
        self.asm.ld32(scratch, string, STR_STATE);
        self.asm
            .e(|e| e.test_ri(W, scratch, Str::PREFIX_FLAG as i32));
        self.asm.jcc(Cond::Ne, slow);
        self.asm.e(|e| e.alu_ri(Alu::And, W, scratch, 7));
        self.asm.cmpi32(scratch, 1);
        self.asm.jcc(Cond::A, slow);
    }

    /// `R[dest] = left <op> right` for two numbers: immediate ints exactly, any mix with a
    /// float in double precision; everything else takes the generic step.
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
        // A constant operand that is no number: the template could never hit.
        let tag = |v: Value| v.to_bits() >> 47;
        let right_const = self.constant(right);
        let left_tag = self.constant(left).map(tag);
        let right_tag = right_const.map(tag);
        let number = |tag: Option<u64>| tag.is_none_or(|t| t <= INT_HI);
        if !number(left_tag) || !number(right_tag) {
            return false;
        }
        let shift = matches!(op, Arith::Lshift | Arith::Rshift);
        let limit = if op == Arith::Rshift { 63 } else { 46 };
        let count = if let (true, Some(value)) = (shift, right_const) {
            let count = value.to_bits() ^ INT_TAG;
            if count > limit {
                return false;
            }
            Some(count as u8)
        } else {
            None
        };
        let slow = self.slow(pc, len);
        if let Some((delta, constant)) = small_delta(op, right_const) {
            if !self.load(RAX, left) { return false; }
            let (float, store) = (self.asm.label(), self.asm.label());
            self.asm.tag(RDX, RAX);
            self.asm.cmpi(RDX, INT_HI);
            self.asm.jcc(Cond::Ne, float);
            if delta != 0 {
                self.asm.shift(Shift::Shl, RAX, 17);
                self.asm.alui(Alu::Add, RAX, delta << 17);
                self.asm.jcc(Cond::O, slow);
                self.asm.shift(Shift::Shr, RAX, 17);
                self.asm.int_tag(RAX);
            }
            let section = core::mem::replace(&mut self.asm.section, Section::Cold);
            self.asm.bind(float);
            self.asm.jcc(Cond::A, slow);
            self.asm.e(|e| e.movq_xr(XMM0, RAX));
            self.asm.imm(RDX, constant.to_bits());
            self.asm.e(|e| e.movq_xr(XMM1, RDX));
            let fop = if op == Arith::Add { SseOp::Add } else { SseOp::Sub };
            self.asm.e(|e| e.sse_rr(fop, XMM0, XMM1));
            self.asm.e(|e| e.movq_rx(RAX, XMM0));
            self.asm.jmp(store);
            self.asm.section = section;
            self.asm.bind(store);
            self.asm.st(RAX, BASE, dest as i64 * 8);
            return true;
        }
        if !self.load(RAX, left) || (count.is_none() && !self.load(RCX, right)) {
            return false;
        }
        let mixed = self.asm.label();
        let store = self.asm.label();
        if op != Arith::TrueDiv {
            let int_only = op.int_only();
            let other = if int_only { slow } else { mixed };
            if left_tag != Some(INT_HI) {
                self.asm.tag(RDX, RAX);
                self.asm.cmpi(RDX, INT_HI);
                self.asm.jcc(Cond::Ne, other);
            }
            if right_tag != Some(INT_HI) && !shift {
                self.asm.tag(RDX, RCX);
                self.asm.cmpi(RDX, INT_HI);
                self.asm.jcc(Cond::Ne, other);
            }
            match op {
                Arith::Mod | Arith::FloorDiv => {
                    // Floored division of the sign-extended payloads (Python's sign rules).
                    self.asm.sext(RAX, RAX);
                    self.asm.sext(RCX, RCX);
                    self.asm.jcc(Cond::E, slow);
                    self.asm.e(|e| e.cqo());
                    self.asm.e(|e| e.idiv_r(X, RCX));
                    let exact = self.asm.label();
                    self.asm.test(RDX);
                    self.asm.jcc(Cond::E, exact);
                    self.asm.mov(R9, RDX);
                    self.asm.alu(Alu::Xor, R9, RCX);
                    self.asm.jcc(Cond::Ns, exact);
                    if op == Arith::Mod {
                        self.asm.alu(Alu::Add, RDX, RCX);
                    } else {
                        self.asm.alui(Alu::Sub, RAX, 1);
                    }
                    self.asm.bind(exact);
                    if op == Arith::Mod {
                        self.asm.mov(RAX, RDX);
                    } else {
                        // Only the minimum payload divided by -1 exceeds the int range.
                        self.asm.cmpi(RAX, 1 << 46);
                        self.asm.jcc(Cond::E, slow);
                    }
                    self.asm.payload(RAX, RAX);
                }
                Arith::Lshift | Arith::Rshift => {
                    if count == Some(0) {
                        self.asm.st(RAX, BASE, dest as i64 * 8);
                        return true;
                    }
                    // XOR the expected tag: a non-int or negative count is above the
                    // unsigned limit. CL then holds the actual count.
                    if count.is_none() {
                        self.asm
                            .pooled(INT_TAG, |e, mem| e.alu_rm(Alu::Xor, X, RCX, mem));
                        self.asm.cmpi(RCX, limit);
                        self.asm.jcc(Cond::A, slow);
                    }
                    let shift_by_count = |asm: &mut Asm, op, rd| match count {
                        Some(n) => asm.shift(op, rd, n),
                        None => asm.e(|e| e.shift_cl(op, X, rd)),
                    };
                    self.asm.shift(Shift::Shl, RAX, 17);
                    if op == Arith::Rshift {
                        shift_by_count(&mut self.asm, Shift::Sar, RAX);
                    } else if count == Some(1) {
                        // SHL defines OF for a count of exactly one.
                        self.asm.shift(Shift::Shl, RAX, 1);
                        self.asm.jcc(Cond::O, slow);
                    } else {
                        // Align the payload's sign with bit 63 so one round trip checks
                        // the 47-bit range directly.
                        self.asm.mov(RDI, RAX);
                        shift_by_count(&mut self.asm, Shift::Shl, RAX);
                        self.asm.mov(R10, RAX);
                        shift_by_count(&mut self.asm, Shift::Sar, R10);
                        self.asm.alu(Alu::Cmp, R10, RDI);
                        self.asm.jcc(Cond::Ne, slow);
                    }
                    self.asm.shift(Shift::Shr, RAX, 17);
                }
                Arith::And | Arith::Or | Arith::Xor => {
                    let alu = match op {
                        Arith::And => Alu::And,
                        Arith::Or => Alu::Or,
                        _ => Alu::Xor,
                    };
                    // Equal int tags survive AND/OR and cancel in XOR.
                    self.asm.alu(alu, RAX, RCX);
                }
                Arith::Mul => {
                    // (left * 2^17) * right fits signed 64 bits iff left * right
                    // fits signed 47 bits, including the negative endpoint.
                    self.asm.shift(Shift::Shl, RAX, 17);
                    self.asm.sext(RCX, RCX);
                    self.asm.e(|e| e.imul_rr(X, RAX, RCX));
                    self.asm.jcc(Cond::O, slow);
                    self.asm.shift(Shift::Shr, RAX, 17);
                }
                Arith::Add | Arith::Sub | Arith::TrueDiv => {
                    let alu = if op == Arith::Add { Alu::Add } else { Alu::Sub };
                    self.asm.shift(Shift::Shl, RAX, 17);
                    self.asm.shift(Shift::Shl, RCX, 17);
                    self.asm.alu(alu, RAX, RCX);
                    self.asm.jcc(Cond::O, slow);
                    self.asm.shift(Shift::Shr, RAX, 17);
                }
            }
            if !matches!(op, Arith::And | Arith::Or) {
                self.asm.int_tag(RAX);
            }
            if int_only {
                self.asm.st(RAX, BASE, dest as i64 * 8);
                return true;
            }
            self.asm.jmp(store);
        }
        self.asm.bind(mixed);
        self.load_double(RAX, XMM0, slow);
        self.load_double(RCX, XMM1, slow);
        if matches!(op, Arith::Mod | Arith::FloorDiv) {
            self.call_leaf(if op == Arith::Mod {
                super::float_divmod::<true> as *const ()
            } else {
                super::float_divmod::<false> as *const ()
            });
            self.asm.cmpi(RAX, super::MISS);
            self.asm.jcc(Cond::E, slow);
        } else {
            let sse = match op {
                Arith::Add => SseOp::Add,
                Arith::Sub => SseOp::Sub,
                Arith::Mul => SseOp::Mul,
                Arith::TrueDiv => {
                    // Drop the sign: reject both zeros but keep NaN in the native path.
                    self.asm.e(|e| e.movq_rx(RDX, XMM1));
                    self.asm.shift(Shift::Shl, RDX, 1);
                    self.asm.jcc(Cond::E, slow);
                    SseOp::Div
                }
                Arith::And
                | Arith::Or
                | Arith::Xor
                | Arith::Mod
                | Arith::FloorDiv
                | Arith::Lshift
                | Arith::Rshift => return false,
            };
            self.asm.e(|e| e.sse_rr(sse, XMM0, XMM1));
            self.asm.e(|e| e.movq_rx(RAX, XMM0));
        }
        self.asm.bind(store);
        self.asm.st(RAX, BASE, dest as i64 * 8);
        true
    }

    /// A typed array's (exact or subclass instance) member that the site's single
    /// `Plan::TypedMember` way pins, on the receiver in `rdx` (the stub arguments are kept for
    /// `miss`): `rax` = the pinned method with the receiver staged at `[rcx]` (`method`), or
    /// the live `length`/`byteLength`/`byteOffset` of a fixed-length view inside its buffer,
    /// boxed. The guards are the interpreter's: the class version, no replaced
    /// `[[Prototype]]`, no own property store (an existing `__dict__` or expando table takes
    /// `miss`), and the kind prototype's keys version and parent link.
    fn js_typed_member(&mut self, member: vm::jit_api::js_cache::TypedMemberHint, method: bool, miss: Label) {
        use crate::ir::field::Field;
        use vm::jit_api::js_cache::MetadataField;
        use vm::js_runtime::buffers::{VIEW_LENGTH_TRACKING, VIEW_PENDING, VIEW_PROTOTYPE};

        self.asm.tag(R10, RDX);
        self.asm.cmpi(R10, HEAP_HI); // Kind::Obj exactly, not the heap range.
        self.asm.jcc(Cond::Ne, miss);
        self.asm.payload(R9, RDX);
        self.asm.ldb(R10, R9, HDR_KIND);
        self.asm.cmpi32(R10, ObjKind::Native as u32);
        self.asm.jcc(Cond::Ne, miss);
        // The class version pins its MRO and every namespace and prototype view on it.
        self.asm.ld(R10, R9, HDR_TY);
        self.asm.cmpm32(R10, TYPE_VERSION, member.version);
        self.asm.jcc(Cond::Ne, miss);
        // The class's published instances are typed arrays.
        self.asm.ld(R11, R9, objects::native::Native::OPERATIONS_OFFSET as i64);
        self.asm.test(R11);
        self.asm.jcc(Cond::E, miss);
        let flags = if method { VIEW_PROTOTYPE } else { VIEW_PROTOTYPE | VIEW_LENGTH_TRACKING | VIEW_PENDING };
        self.asm.ldb(R10, R9, i64::from(Field::JsTaFlags.offset()));
        self.asm.e(|e| e.test_ri(W, R10, i32::from(flags)));
        self.asm.jcc(Cond::Ne, miss);
        if let Some(field) = member.dict_field {
            // The instance `__dict__` past the payload (its operations table's content size).
            self.asm.ld(R11, R11, objects::native::Native::CONTENT_SIZE_OFFSET as i64);
            self.asm.alui(Alu::Add, R11, 7);
            self.asm.alui(Alu::And, R11, -8);
            let at = self.asm.mi(R9, R11, Scale::S1, i64::from(field) * 8);
            self.asm.e(|e| e.mov_rm(X, R10, at));
            self.asm.cmpi(R10, UNBOUND);
        } else {
            self.asm.ld(R10, R9, i64::from(Field::JsTaExpandos.offset()));
            self.asm.cmpi(R10, UNDEFINED);
        }
        self.asm.jcc(Cond::Ne, miss);
        if !member.prototype.is_none() {
            self.asm.imm(R11, member.prototype.to_bits() & Value::PAYLOAD_MASK);
            self.asm.cmpm32(R11, DICT_KEYS_VERSION, member.keys);
            self.asm.jcc(Cond::Ne, miss);
            self.asm.ld(R10, R11, i64::from(Field::DictPrototype.offset()));
            self.asm.cmpi(R10, member.parent.to_bits());
            self.asm.jcc(Cond::Ne, miss);
        }
        let Some(field) = member.field else {
            self.asm.imm(RAX, member.function.to_bits());
            self.asm.st(RDX, RCX, 0);
            return;
        };
        // Inside its buffer (a detach empties it, a shrink may cut it off).
        self.asm.ld(R11, R9, i64::from(Field::JsTaCell.offset()));
        self.asm.ld(R10, R9, i64::from(Field::JsTaByteEnd.offset()));
        self.asm.cmpm(R10, R11, i64::from(Field::BackingByteLen.offset()));
        self.asm.jcc(Cond::A, miss);
        match field {
            MetadataField::Length => self.asm.ld(RAX, R9, i64::from(Field::JsTaLength.offset())),
            MetadataField::ByteOffset => self.asm.ld(RAX, R9, i64::from(Field::JsTaByteOffset.offset())),
            // A fixed view ends `length << shift` bytes past its offset.
            MetadataField::ByteLength => {
                self.asm.mov(RAX, R10);
                self.asm.ld(R11, R9, i64::from(Field::JsTaByteOffset.offset()));
                self.asm.alu(Alu::Sub, RAX, R11);
            }
        }
        // A view's size is far below 2**46: the immediate int's tag on top.
        self.asm.int_tag(RAX);
    }

    /// The member of an instance of a JS class extending `Array` (the receiver in `rdx`; the
    /// stub arguments are kept for `miss`) that the site's single `Plan::ArrayMember` way
    /// pins: `rax` = the member of the class views (a constant the class version pins), or
    /// the value in its `Array.prototype` slot under that dict's keys version (for a method,
    /// still the trained one), with the receiver or `NO_SELF` staged at `[rcx]` (`method`).
    /// The receiver must keep no own property storage (the header flag clear); one that has
    /// some takes `miss`, whose leaf checks it.
    fn js_array_member(&mut self, member: vm::jit_api::js_cache::ArrayMemberHint, method: bool, miss: Label) {
        self.asm.tag(R10, RDX);
        self.asm.cmpi(R10, HEAP_HI); // Kind::Obj exactly: a subclass instance, not an exact array.
        self.asm.jcc(Cond::Ne, miss);
        self.asm.payload(R9, RDX);
        // The class version pins its family (a list) and every prototype view on the walk.
        self.asm.ld(R10, R9, HDR_TY);
        self.asm.cmpm32(R10, TYPE_VERSION, member.version);
        self.asm.jcc(Cond::Ne, miss);
        self.asm.testm32(R9, HDR_AUX, objects::list::JS_PROPERTIES);
        self.asm.jcc(Cond::Ne, miss);
        if let Some(slot) = member.slot {
            self.asm.imm(R11, slot.holder as u64);
            self.asm.cmpm32(R11, DICT_KEYS_VERSION, slot.keys);
            self.asm.jcc(Cond::Ne, miss);
            self.asm.imm(R11, slot.slot as u64);
            self.asm.ld(RAX, R11, 0);
            if method {
                // The receiver binding was decided for the trained member.
                self.asm.cmpi(RAX, member.value.to_bits());
                self.asm.jcc(Cond::Ne, miss);
            }
        } else {
            self.asm.imm(RAX, member.value.to_bits());
        }
        if method {
            if member.binds {
                self.asm.st(RDX, RCX, 0);
            } else {
                self.asm.imm(R8, NO_SELF);
                self.asm.st(R8, RCX, 0);
            }
        }
    }

    fn js_typed_number(&mut self, hint: vm::jit_api::js_cache::TypedIndex, store: bool, miss: Label) {
        use vm::js_runtime::buffers::ElemKind::*;

        // [r9 + rax * width] survives load_double's r10 scratch.
        let at = self.asm.js_typed_address(hint, store, miss);
        if matches!(hint.kind, F32 | F64) {
            if store {
                self.load_double(R8, XMM0, miss);
                if hint.kind == F32 {
                    self.asm.e(|e| e.cvtsd2ss_rr(XMM0, XMM0));
                    self.asm.e(|e| e.movss_mr(at, XMM0));
                } else {
                    self.asm.e(|e| e.movsd_mr(at, XMM0));
                }
            } else {
                if hint.kind == F32 {
                    self.asm.e(|e| forms::cvtss2sd_xmm_xmmm32(e, XMM0, RegMem::Mem(at)));
                    self.asm.e(|e| e.movq_rx(RAX, XMM0));
                } else {
                    self.asm.e(|e| e.mov_rm(X, RAX, at));
                }
                // Match Value::from_f64 even for tag-shaped NaNs written through a
                // byte view. Dropping the sign puts every NaN above infinity.
                let done = self.asm.label();
                self.asm.mov(R10, RAX);
                self.asm.alu(Alu::Add, R10, RAX);
                self.asm.cmpi(R10, f64::INFINITY.to_bits() << 1);
                self.asm.jcc(Cond::Be, done);
                self.asm.pooled(1 << 63, |e, mem| e.alu_rm(Alu::And, X, RAX, mem));
                self.asm.pooled(Value::CANON_NAN, |e, mem| e.alu_rm(Alu::Or, X, RAX, mem));
                self.asm.bind(done);
            }
        } else if store {
            self.asm.tag(R11, R8);
            self.asm.cmpi32(R11, INT_HI as u32);
            self.asm.jcc(Cond::Ne, miss);
            self.asm.e(|e| match hint.kind {
                I8 | U8 => e.mov_mr8(at, R8),
                I16 | U16 => e.mov_mr16(at, R8),
                I32 | U32 => e.mov_mr(W, at, R8),
                _ => unreachable!("non-numeric typed array plan"),
            });
        } else {
            self.asm.e(|e| match hint.kind {
                I8 => e.movsx_rm(X, RAX, Ext::Byte, at),
                I16 => e.movsx_rm(X, RAX, Ext::Word, at),
                I32 => e.movsxd_rm(RAX, at),
                U8 => e.movzx_rm(W, RAX, Ext::Byte, at),
                U16 => e.movzx_rm(W, RAX, Ext::Word, at),
                U32 => e.mov_rm(W, RAX, at),
                _ => unreachable!("non-numeric typed array plan"),
            });
            self.box_signed(RAX);
        }
    }

    /// `double = number` for the value in `value`: an immediate int converted exactly, a
    /// float as is; else `slow` (clobbers `r10`).
    fn load_double(&mut self, value: Gpr, double: Xmm, slow: Label) {
        // Floats lie below the tagged range and immediate ints at its bottom
        // (`TAGGED_MIN..TAGGED_MIN + 2^47`, value.md); floats take one branch.
        let (float, done) = (self.asm.label(), self.asm.label());
        self.asm.cmpi(value, Value::TAGGED_MIN);
        self.asm.jcc(Cond::B, float);
        self.asm.cmpi(value, Value::TAGGED_MIN + (1 << 47));
        self.asm.jcc(Cond::Ae, slow);
        self.asm.sext(R10, value);
        self.asm.e(|e| e.cvtsi2sd_rr(X, double, R10));
        self.asm.jmp(done);
        self.asm.bind(float);
        self.asm.e(|e| e.movq_xr(double, value));
        self.asm.bind(done);
    }

    /// Return to guest code (`PY`), the C caller (`ENTRY`), or a supported continuation,
    /// without materializing a frame. Other returns take the generic step.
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
                    if !self.load(RAX, Operand::R(source)) {
                        return false;
                    }
                }
                None => self.asm.imm(RAX, NONE),
            }
        }
        let (cont, popped) = (self.asm.label(), self.asm.label());
        self.asm.ld(RCX, BASE, RET);
        self.asm.e(|e| e.test_ri(X, RCX, 3));
        self.asm.jcc(Cond::Ne, cont);
        self.asm.ld(RDX, BASE, INFO);
        self.asm.e(|e| e.bt_ri(X, RDX, INFO_FRAME_OBJECT_BIT as u8));
        self.asm.jcc(Cond::B, slow);
        self.asm.mov(R8, RCX);
        self.asm.bind(popped);
        // `rax` goes to the caller's destination (the info's low 16 bits), the caller's
        // frame becomes BASE and the transfer continues at the return address in `r8`.
        self.asm.ld(RSI, BASE, CALLER_BASE);
        self.asm.e(|e| e.movzx_rr(W, RDI, Ext::Word, RDX));
        let slot = self.asm.mi(RSI, RDI, Scale::S8, 0);
        self.asm.e(|e| e.mov_mr(X, slot, RAX));
        self.asm.bump(TH, TH_DEPTH, -1);
        self.asm.mov(BASE, RSI);
        self.asm.mov(RAX, R8);
        self.return_transfer();
        let section = core::mem::replace(&mut self.asm.section, Section::Cold);
        if cached {
            self.asm.bind(self.pcs[pc]);
            let slot = source.expect("cached return has a source slot");
            self.asm.ld(RAX, BASE, slot as i64 * 8);
            self.asm.jmp(fast_body);
        }
        self.asm.bind(cont);
        self.asm.mov(RSI, RCX);
        self.asm.alui(Alu::And, RSI, 3);
        let continuation = self.asm.label();
        self.asm.cmpi(RSI, abi::FrameKind::Entry as u64);
        self.asm.jcc(Cond::Ne, continuation);
        // An unmaterialized ENTRY frame returns rax straight to its native driver.
        self.asm.ld(RDX, BASE, INFO);
        self.asm.e(|e| e.bt_ri(X, RDX, INFO_FRAME_OBJECT_BIT as u8));
        self.asm.jcc(Cond::B, slow);
        self.asm.bump(TH, TH_DEPTH, -1);
        self.asm.jmp(self.to_word);
        self.asm.bind(continuation);
        self.asm.cmpi(RSI, abi::FrameKind::Cont as u64);
        self.asm.jcc(Cond::Ne, slow);
        self.asm.ld(RDX, BASE, INFO);
        self.asm.e(|e| e.bt_ri(X, RDX, INFO_FRAME_OBJECT_BIT as u8));
        self.asm.jcc(Cond::B, slow);
        self.asm.mov(RSI, RDX);
        self.asm.e(|e| e.shift_ri(Shift::Shr, W, RSI, 16));
        let receiver = self.asm.label();
        if source.is_none() {
            // CONT_JS_NEW is an extended id: CONT_EMIT has the same low nibble.
            self.asm.cmpi(RSI, u64::from(vm::frame::CONT_JS_NEW));
            self.asm.jcc(Cond::E, receiver);
        }
        self.asm
            .alui(Alu::And, RSI, i32::from(vm::frame::CONT_ID_MASK));
        let operator = self.asm.label();
        self.asm.cmpi(RSI, u64::from(vm::frame::CONT_OPERATOR));
        self.asm.jcc(Cond::E, operator);
        self.asm.cmpi(RSI, u64::from(vm::frame::CONT_INIT));
        self.asm.jcc(Cond::Ne, slow);
        if source.is_some() {
            self.asm.cmpi(RAX, NONE);
            self.asm.jcc(Cond::Ne, slow);
        }
        // JS `new` receiving None, or a successful Python __init__: the saved instance
        // directly below the header is the call result (vm::frame::return_cont).
        self.asm.bind(receiver);
        self.asm
            .ld(RAX, BASE, -((abi::FRAME_HEADER_SLOTS as i64 + 1) * 8));
        self.asm.mov(R8, RCX);
        self.asm.alui(Alu::And, R8, !3);
        self.asm.jmp(popped);
        // A binary operator's special method (not a comparison) whose result is not
        // `NotImplemented`: the result is the instruction's value.
        self.asm.bind(operator);
        let compare = 16 + vm::dunder::COMPARE_BIT.trailing_zeros();
        self.asm.e(|e| e.bt_ri(X, RDX, compare as u8));
        self.asm.jcc(Cond::B, slow);
        self.asm.cmpi(RAX, Value::NOT_IMPLEMENTED.to_bits());
        self.asm.jcc(Cond::E, slow);
        self.asm.mov(R8, RCX);
        self.asm.alui(Alu::And, R8, !3);
        self.asm.jmp(popped);
        self.asm.section = section;
        true
    }

    /// The transfer to the return address in `rax` of the caller frame now at BASE. Without
    /// the trace engine no anchor byte can stand there, so the transfer's lookup runs inline:
    /// the caller's machine code at the address's map entry when the tier is allowed and the
    /// caller has code there; everything else takes the runtime transfer.
    fn return_transfer(&mut self) {
        if self.input.loop_traces {
            self.asm.jmp(self.to_transfer);
            return;
        }
        self.asm.imm(R11, Value::PAYLOAD_MASK);
        let function = self.asm.m(BASE, FUNC);
        self.asm.e(|e| e.alu_rm(Alu::And, X, R11, function));
        self.asm.ld(KBASE, R11, FUNC_KBASE);
        self.asm.unless_allowed(self.to_continue);
        self.asm.ld(R11, KBASE, K_BASELINE);
        self.asm.test(R11);
        self.asm.jcc(Cond::E, self.to_transfer);
        self.asm.mov(R10, RAX);
        let words = self.asm.m(R11, record_offsets::WORDS as i64);
        self.asm.e(|e| e.alu_rm(Alu::Sub, X, R10, words));
        self.asm.cmpm(R10, R11, record_offsets::NBYTES as i64);
        self.asm.jcc(Cond::Ae, self.to_transfer);
        self.asm.ld(R8, R11, record_offsets::MAP as i64);
        let map = self.asm.mi(R8, R10, Scale::S1, 0);
        self.asm.e(|e| e.mov_rm(W, R8, map));
        self.asm.e(|e| e.test_rr(W, R8, R8));
        self.asm.jcc(Cond::E, self.to_transfer);
        let start = self.asm.m(R11, record_offsets::START as i64);
        self.asm.e(|e| e.alu_rm(Alu::Add, X, R8, start));
        self.asm.e(|e| e.jmp_r(R8));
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
            self.asm.imm(R11, code.jit_entry_address().addr() as u64);
            self.asm.ld(R9, R11, 0);
            self.asm.test(R9);
            self.asm.jcc(Cond::E, body);
            self.asm.ldb(R10, R9, core::mem::offset_of!(vm::jit_api::EntrySlot, trace) as i64);
            self.asm.test(R10);
            self.asm.jcc(Cond::Ne, hook);
            self.asm.bind(body);
            let section = core::mem::replace(&mut self.asm.section, Section::Cold);
            self.asm.bind(hook);
            self.asm.mov(RDI, SHARED);
            self.asm.mov(RSI, TH);
            self.asm.lea(RDX, KBASE, self.delta(pc));
            self.asm.mov(RCX, BASE);
            self.asm.mov(R8, KBASE);
            self.asm.call_far(Far::EnterTrace);
            self.asm.test(RAX);
            self.asm.jcc(Cond::Ne, self.to_leave);
            self.asm.jmp(body);
            self.asm.section = section;
        }
        let slow = self.slow(pc, len);
        if self.input.counters {
            // A tripping counter (1) takes the generic step, which ticks it itself.
            let counter = self.asm.m(KBASE, K_ENTRY_COUNTER);
            self.asm.e(|e| forms::cmp_rm16_imm8(e, RegMem::Mem(counter), 1));
            self.asm.jcc(Cond::E, slow);
        }
        self.asm.lea(
            RDX,
            BASE,
            ((framesize + abi::FRAME_HEADER_SLOTS) * 8) as i64,
        );
        self.asm.cmpm(RDX, TH, TH_STACK_END);
        self.asm.jcc(Cond::A, slow);
        self.asm
            .alui(Alu::Sub, RDX, (abi::FRAME_HEADER_SLOTS * 8) as i32);
        self.asm.cmpm(RDX, TH, TH_HIGH_WATER);
        let low = self.asm.label();
        self.asm.jcc(Cond::Be, low);
        self.asm.st(RDX, TH, TH_HIGH_WATER);
        self.asm.bind(low);
        if first < locals {
            self.asm.imm(R8, UNBOUND);
            for slot in first..locals {
                self.asm.st(R8, BASE, slot as i64 * 8);
            }
        }
        if self.input.counters {
            let counter = self.asm.m(KBASE, K_ENTRY_COUNTER);
            self.asm.e(|e| forms::sub_rm16_imm8(e, RegMem::Mem(counter), 1));
        }
        true
    }

    /// Loads the object in `R[source]` into `rax`, branches to `slow` unless it is a heap
    /// value (with `numbers`, also an immediate int or a float), and leaves its address (an
    /// immediate's payload) in `rdx` and its type's version in `edi`. A version guard
    /// matches an immediate only for a plan recorded on an `int` or `float` receiver, whose
    /// hit reads nothing of the receiver (`rdx` is no address then).
    fn heap_version(&mut self, source: usize, slow: Label, numbers: bool) -> bool {
        if !self.load(RAX, Operand::R(source)) {
            return false;
        }
        let (immediate, typed) = (self.asm.label(), self.asm.label());
        let below = if numbers { immediate } else { slow };
        self.asm.cmpi(RAX, Value::HEAP_MIN);
        self.asm.jcc(Cond::B, below);
        self.asm.payload(RDX, RAX);
        self.asm.ld(RSI, RDX, HDR_TY);
        self.asm.bind(typed);
        self.asm.ld32(RDI, RSI, TYPE_VERSION);
        if numbers {
            let (int, float) = self.input.numbers;
            let section = core::mem::replace(&mut self.asm.section, Section::Cold);
            self.asm.bind(immediate);
            self.asm.payload(RDX, RAX);
            self.asm.imm(RSI, int as u64);
            self.asm.tag(RCX, RAX);
            self.asm.cmpi(RCX, INT_HI);
            self.asm.jcc(Cond::E, typed);
            // Below the tagged space every value is a float.
            self.asm.cmpi(RCX, TAG_BASE);
            self.asm.jcc(Cond::Ae, slow);
            self.asm.imm(RSI, float as u64);
            self.asm.jmp(typed);
            self.asm.section = section;
        }
        true
    }

    /// Branches to `to` when `edi` is `version`.
    fn on_version(&mut self, version: u32, to: Label) {
        self.asm.cmpi32(RDI, version);
        self.asm.jcc(Cond::E, to);
    }

    /// Branches to `slow` unless `edi` is `version`.
    fn off_version(&mut self, version: u32, slow: Label) {
        self.asm.cmpi32(RDI, version);
        self.asm.jcc(Cond::Ne, slow);
    }

    /// `r9` = inline value `index` of the `Instance` at `rdx`, or `slow` when it is beyond
    /// the instance's used slots or unset.
    fn inline_value(&mut self, index: u32, slow: Label) -> bool {
        if index > 4095 {
            return false;
        }
        self.inline_index_check(index, slow);
        self.asm.ld(R9, RDX, INLINE_VALUES + i64::from(index) * 8);
        self.asm.cmpi(R9, UNBOUND);
        self.asm.jcc(Cond::E, slow);
        true
    }

    /// Branches to `slow` unless inline slot `index` is below the `Instance`'s used count.
    fn inline_index_check(&mut self, index: u32, slow: Label) {
        self.asm.ld32(R8, RDX, HDR_AUX);
        self.asm.e(|e| e.shift_ri(Shift::Shr, W, R8, 8));
        self.asm.e(|e| e.alu_ri(Alu::And, W, R8, 0xff));
        self.asm.cmpi32(R8, index);
        self.asm.jcc(Cond::Be, slow);
    }

    /// `r10` = trailing field `field` of the builtin-family object at `rdx` (a subclass
    /// instance), located by the first `objects::instance::KNOWN_FIELDS` formula whose family
    /// and pinned word match, or by a published native payload's content size, then `loaded`;
    /// `slow` when none does. Uses `r8`.
    fn family_field(&mut self, field: u32, loaded: Label, slow: Label) {
        let tail = i64::from(field) * 8;
        for &(kind, at) in objects::instance::KNOWN_FIELDS {
            let next = self.asm.label();
            self.asm.ldb(R8, RDX, HDR_KIND);
            self.asm.cmpi32(R8, kind as u32);
            self.asm.jcc(Cond::Ne, next);
            if let Some(pin) = at.pin {
                if pin.wide {
                    self.asm.ld(R8, RDX, pin.offset as i64);
                    if pin.mask != u64::MAX {
                        self.asm.imm(R10, pin.mask);
                        self.asm.alu(Alu::And, R8, R10);
                    }
                    self.asm.cmpi(R8, pin.value);
                } else {
                    self.asm.ld32(R8, RDX, pin.offset as i64);
                    if pin.mask != u64::from(u32::MAX) {
                        self.asm.e(|e| e.alu_ri(Alu::And, W, R8, pin.mask as i32));
                    }
                    self.asm.cmpi32(R8, pin.value as u32);
                }
                self.asm.jcc(Cond::Ne, next);
            }
            if let Some(count) = at.count {
                // `round_up(base + (count << shift), 8) + extra`, from the length word.
                if count.wide {
                    self.asm.ld(R8, RDX, count.offset as i64);
                } else {
                    self.asm.ld32(R8, RDX, count.offset as i64);
                }
                if at.shift != 0 {
                    self.asm.shift(Shift::Shl, R8, at.shift as u8);
                }
                let aligned = at.base % 8 == 0 && at.shift >= 3;
                self.asm.alui(Alu::Add, R8, (at.base + if aligned { 0 } else { 7 }) as i32);
                if !aligned {
                    self.asm.alui(Alu::And, R8, -8);
                }
                let mem = self.asm.mi(RDX, R8, Scale::S1, at.extra as i64 + tail);
                self.asm.e(|e| e.mov_rm(X, R10, mem));
            } else {
                self.asm.ld(R10, RDX, at.offset(0) as i64 + tail);
            }
            self.asm.jmp(loaded);
            self.asm.bind(next);
        }
        // A published native payload: its static operations table holds the content size.
        self.asm.ldb(R8, RDX, HDR_KIND);
        self.asm.cmpi32(R8, ObjKind::Native as u32);
        self.asm.jcc(Cond::Ne, slow);
        self.asm.ld(R8, RDX, objects::native::Native::OPERATIONS_OFFSET as i64);
        self.asm.test(R8);
        self.asm.jcc(Cond::E, slow);
        self.asm.ld(R8, R8, objects::native::Native::CONTENT_SIZE_OFFSET as i64);
        self.asm.alui(Alu::Add, R8, 7);
        self.asm.alui(Alu::And, R8, -8);
        let mem = self.asm.mi(RDX, R8, Scale::S1, tail);
        self.asm.e(|e| e.mov_rm(X, R10, mem));
        self.asm.jmp(loaded);
    }

    /// The guard chain of `plans` on the object in `R[source]`: each hit leaves its value in
    /// `r9` and continues at `done`; no match takes `slow`.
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
            self.asm.jmp(slow);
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
                Hit::Constant(bits) => self.asm.imm(R9, bits),
                Hit::OfClass(bits, class_version) => {
                    self.asm.cmpm32(RDX, TYPE_VERSION, class_version);
                    self.asm.jcc(Cond::Ne, slow);
                    self.asm.imm(R9, bits);
                }
                Hit::Unshadowed(bits, field) => {
                    if field == u32::from(objects::instance::INLINE_DICT_FIELD) {
                        self.asm.ldb(R8, RDX, HDR_KIND);
                        self.asm.cmpi32(R8, ObjKind::Instance as u32);
                        self.asm.jcc(Cond::Ne, slow);
                        // While `limit != 0` (bits 16..24 of `hdr.aux`), no dict exists.
                        self.asm.ld32(R8, RDX, HDR_AUX);
                        self.asm.e(|e| e.test_ri(W, R8, 0x00ff_0000));
                        self.asm.jcc(Cond::E, slow);
                        self.asm.imm(R9, bits);
                    } else {
                        if field > 4000 {
                            return false;
                        }
                        let plain = self.asm.label();
                        let loaded = self.asm.label();
                        self.asm.ldb(R8, RDX, HDR_KIND);
                        self.asm.cmpi32(R8, ObjKind::Instance as u32);
                        self.asm.jcc(Cond::Ne, plain);
                        // The trailing fields follow the inline slots (`capacity` of them).
                        self.asm.ld32(R10, RDX, HDR_AUX);
                        self.asm.e(|e| e.alu_ri(Alu::And, W, R10, 0xff));
                        let at = self
                            .asm
                            .mi(RDX, R10, Scale::S8, INLINE_VALUES + i64::from(field) * 8);
                        self.asm.e(|e| e.mov_rm(X, R10, at));
                        self.asm.jmp(loaded);
                        self.asm.bind(plain);
                        self.family_field(field, loaded, slow);
                        self.asm.bind(loaded);
                        self.asm.cmpi(R10, UNBOUND);
                        self.asm.jcc(Cond::Ne, slow);
                        self.asm.imm(R9, bits);
                    }
                }
            }
            if plan != last.saturating_sub(1) {
                self.asm.jmp(done);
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
        self.asm.st(R9, BASE, ins.a() as i64 * 8);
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
        self.asm.st(R9, BASE, ins.a() as i64 * 8);
        self.asm.st(RAX, BASE, (ins.a() as i64 + 2) * 8);
        true
    }

    /// `STORE_ATTR_DICT` into an unwatched `Instance`: overwriting a set inline value, or
    /// appending the next one; gaps and watched owners take the generic step.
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
        self.asm.ld(R10, BASE, ins.a() as i64 * 8);
        self.asm.guard_element_store(RDX, R10, slow);
        let (overwrite, done) = (self.asm.label(), self.asm.label());
        let slot = INLINE_VALUES + i64::from(index) * 8;
        self.asm.ld32(R8, RDX, HDR_AUX);
        self.asm.mov(R9, R8);
        self.asm.e(|e| e.shift_ri(Shift::Shr, W, R9, 8));
        self.asm.e(|e| e.alu_ri(Alu::And, W, R9, 0xff));
        self.asm.cmpi32(R9, index);
        self.asm.jcc(Cond::A, overwrite);
        self.asm.jcc(Cond::Ne, slow);
        self.asm.mov(R9, R8);
        self.asm.e(|e| e.shift_ri(Shift::Shr, W, R9, 16));
        self.asm.e(|e| e.alu_ri(Alu::And, W, R9, 0xff));
        self.asm.cmpi32(R9, index);
        self.asm.jcc(Cond::Be, slow);
        self.asm.st(R10, RDX, slot);
        self.asm.e(|e| e.alu_ri(Alu::Add, W, R8, 1 << 8));
        self.asm.st32(R8, RDX, HDR_AUX);
        self.asm.jmp(done);
        self.asm.bind(overwrite);
        self.asm.ld(R9, RDX, slot);
        self.asm.cmpi(R9, UNBOUND);
        self.asm.jcc(Cond::E, slow);
        self.asm.st(R10, RDX, slot);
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
                if !self.load(RAX, Operand::R(slot as usize)) {
                    return false;
                }
            }
            CellSource::LazySlot(_) => return false,
            CellSource::Value(_) if op == Op::STORE_CELL => return false,
            CellSource::Closure(entry) | CellSource::Value(entry) => {
                // The payload mask stays in R11 for the three heap words.
                self.asm.imm(R11, Value::PAYLOAD_MASK);
                self.asm.ld(RAX, BASE, FUNC);
                self.asm.alu(Alu::And, RAX, R11);
                self.asm.ld(RAX, RAX, FUNC_CLOSURE);
                self.asm.alu(Alu::And, RAX, R11);
                self.asm.ld(RAX, RAX, TUPLE_ITEMS + i64::from(entry) * 8);
                // A captured value is what both `LOAD_CELL` and `CELL_REF` give.
                if op == Op::CELL_REF || matches!(desc.source, CellSource::Value(_)) {
                    self.asm.st(RAX, BASE, slot as i64 * 8);
                    return true;
                }
                self.asm.alu(Alu::And, RAX, R11);
            }
        }
        if op == Op::CELL_REF {
            self.asm.st(RAX, BASE, slot as i64 * 8);
            return true;
        }
        if matches!(desc.source, CellSource::Slot(_)) {
            self.asm.payload(RAX, RAX);
        }
        let slow = self.slow(pc, len);
        if op == Op::STORE_CELL {
            self.asm.ld(RCX, BASE, slot as i64 * 8);
            self.asm.guard_element_store(RAX, RCX, slow);
            self.asm.st(RCX, RAX, CELL_CONTENTS);
        } else {
            self.asm.ld(RCX, RAX, CELL_CONTENTS);
            self.asm.cmpi(RCX, UNBOUND);
            self.asm.jcc(Cond::E, slow);
            self.asm.st(RCX, BASE, slot as i64 * 8);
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
        if ins.d() == 0 { self.asm.imm(RSI, UNBOUND); } else { self.asm.ld(RSI, BASE, slot as i64 * 8); }
        self.asm.mov(RDI, TH);
        self.call_leaf(super::try_cell as *const ());
        let slow = self.slow(pc, len);
        self.asm.cmpi(RAX, super::MISS);
        self.asm.jcc(Cond::E, slow);
        self.asm.st(RAX, BASE, slot as i64 * 8);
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
        self.asm.ld(RCX, BASE, FUNC);
        self.asm.payload(RCX, RCX);
        self.dict_version(RCX, FUNC_GLOBALS, globals, slow);
        if builtins != 0 {
            self.dict_version(RCX, FUNC_BUILTINS, builtins, slow);
        }
        self.asm.imm(RSI, slot.addr() as u64);
        self.asm.ld(RAX, RSI, 0);
        self.asm.st(RAX, BASE, ins.a() as i64 * 8);
        true
    }

    /// Branches to `slow` unless the value at `[function + field]` is an exact dict whose
    /// keys version is `version` (clobbers `rdx`, `rdi`).
    fn dict_version(&mut self, function: Gpr, field: i64, version: u32, slow: Label) {
        self.asm.ld(RDX, function, field);
        self.asm.tag(RDI, RDX);
        self.asm.cmpi(RDI, DICT_HI);
        self.asm.jcc(Cond::Ne, slow);
        self.asm.payload(RDX, RDX);
        self.asm.cmpm32(RDX, DICT_KEYS_VERSION, version);
        self.asm.jcc(Cond::Ne, slow);
    }

    /// `NEG`: `R[A] = -R[D]` for an immediate int (overflow takes the generic step) or a
    /// float.
    fn neg(&mut self, pc: usize, len: usize, ins: Ins) -> bool {
        if ins.a() * 8 > MAX_SLOT_BYTES {
            return false;
        }
        let slow = self.slow(pc, len);
        let (float, store) = (self.asm.label(), self.asm.label());
        if !self.load(RAX, Operand::R(ins.d())) {
            return false;
        }
        self.asm.tag(RDX, RAX);
        self.asm.cmpi(RDX, INT_HI);
        self.asm.jcc(Cond::B, float);
        self.asm.jcc(Cond::Ne, slow);
        self.asm.mov(RSI, RAX);
        self.asm.shift(Shift::Shl, RSI, 17);
        self.asm.e(|e| e.neg_r(X, RSI));
        self.asm.jcc(Cond::O, slow);
        self.asm.shift(Shift::Shr, RSI, 17);
        self.asm.int_tag(RSI);
        self.asm.jmp(store);
        // A float: the sign bit flips.
        self.asm.bind(float);
        self.asm.imm(R11, 1 << 63);
        self.asm.mov(RSI, RAX);
        self.asm.alu(Alu::Xor, RSI, R11);
        self.asm.bind(store);
        self.asm.st(RSI, BASE, ins.a() as i64 * 8);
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
        if !self.load(RAX, Operand::R(ins.b())) {
            return false;
        }
        self.asm.tag(RDX, RAX);
        self.asm.payload(RSI, RAX);
        self.asm.cmpi(RDX, TUPLE_HI);
        self.asm.jcc(Cond::Ne, list);
        let length = self.asm.m(RSI, TUPLE_LEN);
        self.asm.e(|e| e.alu_mi(Alu::Cmp, X, length, count as i32));
        self.asm.jcc(Cond::Ne, slow);
        self.asm.lea(R8, RSI, TUPLE_ITEMS);
        self.asm.jmp(copy);
        self.asm.bind(list);
        self.asm.cmpi(RDX, LIST_HI);
        self.asm.jcc(Cond::Ne, slow);
        let length = self.asm.m(RSI, LIST_LEN);
        self.asm.e(|e| e.alu_mi(Alu::Cmp, X, length, count as i32));
        self.asm.jcc(Cond::Ne, slow);
        self.asm.ld(R8, RSI, LIST_ITEMS);
        self.asm.bind(copy);
        for index in 0..count {
            self.asm.ld(R9, R8, index as i64 * 8);
            self.asm.st(R9, BASE, (dest + index) as i64 * 8);
        }
        true
    }

    /// Python `BOOL`/`NOT`, using the same exact-type checks as a conditional branch.
    fn truth_value(&mut self, pc: usize, len: usize, ins: Ins, negate: bool) -> bool {
        if ins.a() * 8 > MAX_SLOT_BYTES || !self.load(RAX, Operand::R(ins.d())) {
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
        if ins.a() * 8 > MAX_SLOT_BYTES || !self.load(RAX, Operand::R(ins.d())) {
            return false;
        }
        let slow = self.slow(pc, len);
        self.asm.tag(RDX, RAX);
        self.asm.cmpi(RDX, INT_HI);
        if invert {
            self.asm.jcc(Cond::Ne, slow);
            self.asm.pooled(Value::PAYLOAD_MASK, |e, mem| e.alu_rm(Alu::Xor, X, RAX, mem));
        } else {
            let store = self.asm.label();
            self.asm.jcc(Cond::Be, store);
            self.asm.cmpi(RDX, BIGINT_HI);
            self.asm.jcc(Cond::E, store);
            self.asm.cmpi(RDX, FALSE >> 47);
            self.asm.jcc(Cond::Ne, slow);
            self.asm.pooled(FALSE ^ (INT_HI << 47), |e, mem| e.alu_rm(Alu::Xor, X, RAX, mem));
            self.asm.bind(store);
        }
        self.asm.st(RAX, BASE, ins.a() as i64 * 8);
        true
    }

    /// Leaves in `r10` the items, in `r9` the length and in `r8` the address of the exact
    /// list (or, with `tuples`, tuple) in `rax`, and in `rsi` the in-range position the
    /// immediate int in `rcx` selects (a negative index counts from the end once); else
    /// `slow`.
    fn sequence_index(&mut self, tuples: bool, slow: Label) {
        let (found, tuple) = (self.asm.label(), self.asm.label());
        self.asm.tag(RDX, RCX);
        self.asm.cmpi(RDX, INT_HI);
        self.asm.jcc(Cond::Ne, slow);
        self.asm.sext(RSI, RCX);
        self.asm.tag(RDI, RAX);
        self.asm.payload(R8, RAX);
        self.asm.cmpi(RDI, LIST_HI);
        self.asm.jcc(Cond::Ne, if tuples { tuple } else { slow });
        self.asm.ld(R9, R8, LIST_LEN);
        self.asm.ld(R10, R8, LIST_ITEMS);
        self.asm.jmp(found);
        self.asm.bind(tuple);
        if tuples {
            self.asm.cmpi(RDI, TUPLE_HI);
            self.asm.jcc(Cond::Ne, slow);
            self.asm.ld(R9, R8, TUPLE_LEN);
            self.asm.lea(R10, R8, TUPLE_ITEMS);
        }
        self.asm.bind(found);
        self.in_range(RSI, R9, slow);
    }

    /// `index += length` when negative, then `slow` unless `index < length` unsigned
    /// (clobbers `r12`).
    fn in_range(&mut self, index: Gpr, length: Gpr, slow: Label) {
        self.asm.mov(R12, index);
        self.asm.alu(Alu::Add, R12, length);
        self.asm.test(index);
        self.asm.e(|e| e.cmov_rr(Cond::S, X, index, R12));
        self.asm.alu(Alu::Cmp, index, length);
        self.asm.jcc(Cond::Ae, slow);
    }

    /// `GET_ITEM` (and its list/tuple forms), `GET_ITEM_K`: an exact list or tuple indexed by
    /// an immediate int, or an exact one-byte-wide str (its shared one-character string).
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
        if !self.load(RAX, Operand::R(ins.b())) || !self.load(RCX, key) {
            return false;
        }
        let string = self.asm.label();
        self.asm.tag(RDX, RAX);
        self.asm.cmpi(RDX, STR_HI);
        self.asm.jcc(Cond::E, string);
        self.sequence_index(true, slow);
        let item = self.asm.mi(R10, RSI, Scale::S8, 0);
        self.asm.e(|e| e.mov_rm(X, RDI, item));
        self.asm.st(RDI, BASE, ins.a() as i64 * 8);
        let next = self.pcs[pc + len];
        let section = core::mem::replace(&mut self.asm.section, Section::Cold);
        self.asm.bind(string);
        self.asm.tag(RDX, RCX);
        self.asm.cmpi(RDX, INT_HI);
        self.asm.jcc(Cond::Ne, slow);
        self.asm.sext(RSI, RCX);
        self.asm.payload(R8, RAX);
        self.one_byte_wide(R8, R9, slow);
        self.asm.ld(R9, R8, STR_LENGTH);
        self.in_range(RSI, R9, slow);
        let byte = self.asm.mi(R8, RSI, Scale::S1, STR_DATA);
        self.asm.e(|e| e.movzx_rm(W, R12, Ext::Byte, byte));
        self.latin1(R12, RDI, slow);
        self.asm.st(RDI, BASE, ins.a() as i64 * 8);
        self.asm.jmp(next);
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
        if !self.load(RSI, Operand::R(ins.b())) || !self.load(RDX, key) {
            return false;
        }
        let (string, hashed, general, compare) = (
            self.asm.label(),
            self.asm.label(),
            self.asm.label(),
            self.asm.label(),
        );
        let (helper, done) = (self.asm.label(), self.asm.label());
        self.asm.tag(RCX, RSI);
        self.asm.cmpi(RCX, DICT_HI);
        self.asm.jcc(Cond::Ne, helper);
        // The hash in `r8`.
        self.asm.tag(RCX, RDX);
        self.asm.cmpi(RCX, INT_HI);
        self.asm.jcc(Cond::Ne, string);
        self.asm.sext(R8, RDX);
        self.asm.jmp(hashed);
        self.asm.bind(string);
        self.asm.cmpi(RCX, STR_HI);
        self.asm.jcc(Cond::Ne, helper);
        self.asm.payload(R9, RDX);
        self.asm.ld(R8, R9, STR_HASH);
        self.asm.bind(hashed);
        self.asm.alui(Alu::Cmp, R8, -1);
        self.asm.jcc(Cond::E, helper);
        // The first slot of a one-byte index table.
        self.asm.payload(R9, RSI);
        self.asm.ldb(RCX, R9, DICT_MODE);
        self.asm.e(|e| e.test_ri(W, RCX, i32::from(objects::dict::MODE_INLINE | objects::dict::MODE_DETACHED)));
        self.asm.jcc(Cond::Ne, helper);
        self.asm.ld(R10, R9, DICT_SLOTS);
        self.asm.alui(Alu::Sub, R10, 1);
        self.asm.cmpi(R10, DICT_BYTE_SLOTS - 1);
        self.asm.jcc(Cond::A, helper);
        self.asm.alu(Alu::And, R10, R8);
        self.asm.ld(R11, R9, DICT_INDICES);
        let bucket = self.asm.mi(R11, R10, Scale::S1, 0);
        self.asm.e(|e| e.movzx_rm(W, R10, Ext::Byte, bucket));
        self.asm.cmpi32(R10, DICT_BYTE_SENTINEL);
        self.asm.jcc(Cond::Ae, helper);
        self.asm.ld(R11, R9, DICT_ENTRIES);
        self.asm
            .e(|e| e.test_ri(W, RCX, i32::from(objects::dict::MODE_GENERAL)));
        self.asm.jcc(Cond::Ne, general);
        // Compact entries: key, value.
        self.asm.shift(Shift::Shl, R10, 4);
        self.asm.alu(Alu::Add, R11, R10);
        self.asm.jmp(compare);
        // General entries: hash, key, value.
        self.asm.bind(general);
        let triple = self.asm.mi(R10, R10, Scale::S2, 0);
        self.asm.e(|e| e.lea(X, R10, triple));
        self.asm.shift(Shift::Shl, R10, 3);
        self.asm.alu(Alu::Add, R11, R10);
        self.asm.alui(Alu::Add, R11, 8);
        self.asm.bind(compare);
        self.asm.cmpm(RDX, R11, 0);
        self.asm.jcc(Cond::Ne, helper);
        self.asm.ld(RAX, R11, 8);
        self.asm.bind(done);
        self.asm.st(RAX, BASE, ins.a() as i64 * 8);
        let section = core::mem::replace(&mut self.asm.section, Section::Cold);
        self.asm.bind(helper);
        self.asm.mov(RDI, TH);
        let probe: unsafe extern "C" fn(*mut Thread, Value, Value) -> u64 = dict_item;
        self.asm.imm(R11, (probe as usize) as u64);
        self.asm.e(|e| e.call_r(R11));
        self.asm.cmpi(RAX, Value::MISSING.to_bits());
        self.asm.jcc(Cond::E, slow);
        self.asm.jmp(done);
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
        if !self.load(R9, Operand::R(ins.b()))
            || !self.load(R10, Operand::R(ins.c()))
            || !self.load(RAX, Operand::R(ins.a()))
        {
            return false;
        }
        let helper: unsafe extern "C" fn(*mut Thread, Value, Value, Value) -> u64 = dict_store;
        let args = [Arg::Reg(R9), Arg::Reg(R10), Arg::Reg(RAX)];
        self.call_published(pc, len, helper as usize, &args, None, false);
        self.asm.cmpi(RAX, Value::MISSING.to_bits());
        self.asm.jcc(Cond::E, slow);
        true
    }

    /// `DEL_ITEM`: `del R[A][R[B]]` for an exact dict holding the key, through
    /// [`dict_remove`] with the instruction published; anything else takes the generic step.
    fn del_item(&mut self, pc: usize, len: usize, ins: Ins) -> bool {
        if len != 2 {
            return false;
        }
        let slow = self.slow(pc, len);
        if !self.load(R9, Operand::R(ins.a())) || !self.load(R10, Operand::R(ins.b())) {
            return false;
        }
        self.asm.tag(RCX, R9);
        self.asm.cmpi(RCX, DICT_HI);
        self.asm.jcc(Cond::Ne, slow);
        let helper: unsafe extern "C" fn(*mut Thread, Value, Value) -> u64 = dict_remove;
        let args = [Arg::Reg(R9), Arg::Reg(R10)];
        self.call_published(pc, len, helper as usize, &args, None, false);
        self.asm.cmpi(RAX, Value::MISSING.to_bits());
        self.asm.jcc(Cond::E, slow);
        true
    }

    /// `rd` = the runtime's shared one-character string of the byte in `byte`
    /// (`string::char_at`); a character without one takes `slow`.
    fn latin1(&mut self, byte: Gpr, rd: Gpr, slow: Label) {
        self.asm.ld(R11, RSP, F_INTERP);
        let at = self.asm.mi(R11, byte, Scale::S8, INTERP_LATIN1);
        self.asm.e(|e| e.mov_rm(X, rd, at));
        self.asm.cmpi(rd, UNBOUND);
        self.asm.jcc(Cond::E, slow);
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
        if !self.load(RAX, Operand::R(ins.b())) || !self.load(RCX, key) {
            return false;
        }
        self.sequence_index(false, slow);
        let aux = self.asm.m(R8, HDR_AUX);
        self.asm.e(|e| e.alu_mi(Alu::Cmp, W, aux, 0));
        self.asm.jcc(Cond::Ne, slow);
        self.asm.ldb(R11, R8, LIST_SORTING);
        self.asm.e(|e| e.test_rr(W, R11, R11));
        self.asm.jcc(Cond::Ne, slow);
        self.asm.ld(RDX, BASE, ins.a() as i64 * 8);
        self.asm.guard_indexed_store(R8, RDX, RSI, RAX, slow);
        let item = self.asm.mi(R10, RSI, Scale::S8, 0);
        self.asm.e(|e| e.mov_mr(X, item, RDX));
        true
    }

    /// Loads the iterator in `R[source]` into `rax` and its address into `rcx`, branching to
    /// `slow` unless it is a heap object of the type at `ty`.
    fn iterator_of(&mut self, source: usize, ty: usize, slow: Label) -> bool {
        if !self.load(RAX, Operand::R(source)) {
            return false;
        }
        self.asm.cmpi(RAX, Value::HEAP_MIN);
        self.asm.jcc(Cond::B, slow);
        self.asm.payload(RCX, RAX);
        self.asm.imm(R11, ty as u64);
        self.asm.cmpm(R11, RCX, HDR_TY);
        self.asm.jcc(Cond::Ne, slow);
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
        self.asm.imm(RAX, UNBOUND);
        for slot in first..first + count {
            self.asm.st(RAX, BASE, slot as i64 * 8);
        }
        true
    }

    /// `LIST_APPEND`: `R[A].append(R[D])` into an exact, unsorted list.
    fn list_append(&mut self, pc: usize, len: usize, ins: Ins) -> bool {
        if ins.a() * 8 > MAX_SLOT_BYTES || ins.d() * 8 > MAX_SLOT_BYTES {
            return false;
        }
        let slow = self.slow(pc, len);
        self.asm.ld(RAX, BASE, ins.a() as i64 * 8);
        self.asm.ld(R10, BASE, ins.d() as i64 * 8);
        self.append(pc, len, slow, None);
        true
    }

    /// `rax.append(r10)` for an exact list `rax` that is not being sorted: a leaf store within
    /// the capacity (unless the store needs the barrier), else [`list_append`] with the
    /// instruction at `pc` published (its `None` result to `R[dest]`, if given). Anything
    /// else goes to `slow`.
    fn append(&mut self, pc: usize, len: usize, slow: Label, dest: Option<usize>) {
        self.asm.tag(RDX, RAX);
        self.asm.cmpi(RDX, LIST_HI);
        self.asm.jcc(Cond::Ne, slow);
        self.asm.payload(RSI, RAX);
        self.asm.ldb(R11, RSI, LIST_SORTING);
        self.asm.e(|e| e.test_rr(W, R11, R11));
        self.asm.jcc(Cond::Ne, slow);
        let (grow, done) = (self.asm.label(), self.asm.label());
        self.asm.ld(RDI, RSI, LIST_LEN);
        self.asm.cmpm(RDI, RSI, LIST_CAP);
        self.asm.jcc(Cond::Ae, grow);
        self.asm.ld(R9, RSI, LIST_ITEMS);
        self.asm.guard_indexed_store(RSI, R10, RDI, RDX, slow);
        let item = self.asm.mi(R9, RDI, Scale::S8, 0);
        self.asm.e(|e| e.mov_mr(X, item, R10));
        self.asm.alui(Alu::Add, RDI, 1);
        self.asm.st(RDI, RSI, LIST_LEN);
        self.asm.bind(done);
        let section = core::mem::replace(&mut self.asm.section, Section::Cold);
        self.asm.bind(grow);
        let helper: unsafe extern "C" fn(*mut Thread, Value, Value) -> u64 = list_append;
        self.call_published(
            pc,
            len,
            helper as usize,
            &[Arg::Reg(RAX), Arg::Reg(R10)],
            dest,
            true,
        );
        self.asm.jmp(done);
        self.asm.section = section;
    }

    /// Calls the C helper at `helper` with TH and `args` (in `rsi`, `rdx`, `rcx`, `r8`;
    /// register arguments are none of those) and the instruction at `pc` published as the
    /// interpreter's `slow!` publishes it: `ERR` leaves with `EXIT_RAISE` at the instruction;
    /// the result goes to `R[dest]`, if given; then, with `allowed`, a call that switched the
    /// tier off continues in the interpreter after the instruction (without, the result stays
    /// in `rax` and the caller finishes the instruction).
    fn call_published(
        &mut self,
        pc: usize,
        len: usize,
        helper: usize,
        args: &[Arg],
        dest: Option<usize>,
        allowed: bool,
    ) {
        self.publish(pc);
        for (&target, &arg) in [RSI, RDX, RCX, R8].iter().zip(args) {
            match arg {
                Arg::Reg(source) => self.asm.mov(target, source),
                Arg::Slot(slot) => self.asm.lea(target, BASE, slot as i64 * 8),
                Arg::Imm(value) => self.asm.imm(target, value),
            }
        }
        self.asm.mov(RDI, TH);
        self.asm.imm(R11, helper as u64);
        self.asm.e(|e| e.call_r(R11));
        self.finish_call(pc, len, dest, allowed);
    }

    /// Publishes the instruction at `pc`: its address and BASE in the thread.
    fn publish(&mut self, pc: usize) {
        self.asm.lea(R11, KBASE, self.delta(pc));
        self.asm.st(R11, TH, TH_PC);
        self.asm.st(BASE, TH, TH_BASE);
    }

    /// After a published helper call (result in `rax`): `ERR` leaves with `EXIT_RAISE`, the
    /// result goes to `R[dest]` if given, and with `allowed` a switched-off tier continues in
    /// the interpreter after the instruction.
    fn finish_call(&mut self, pc: usize, len: usize, dest: Option<usize>, allowed: bool) {
        let (raise, off) = (self.to_raise, self.asm.label());
        self.asm.cmpi(RAX, Value::ERR.to_bits());
        self.asm.jcc(Cond::E, raise);
        if let Some(dest) = dest {
            self.asm.st(RAX, BASE, dest as i64 * 8);
        }
        if allowed {
            self.asm.unless_allowed(off);
        }
        // Already out of line (a slow path): the exits below follow in the same section, so
        // the call's continuation jumps over them.
        let cont = self.asm.label();
        let cold = self.asm.section == Section::Cold;
        if cold {
            self.asm.jmp(cont);
        }
        let section = core::mem::replace(&mut self.asm.section, Section::Cold);
        self.asm.bind(off);
        self.asm.lea(RAX, KBASE, self.delta(pc + len));
        self.asm.jmp(self.to_continue);
        self.asm.section = section;
        if cold {
            self.asm.bind(cont);
        }
    }

    /// `GET_ITER` of an exact list, tuple, str or dict or a `range`: [`get_iter`] with the
    /// instruction published; a generator is its own iterator; anything else takes the
    /// generic step.
    fn get_iter(&mut self, pc: usize, len: usize, ins: Ins) -> bool {
        if self.input.code.has_flags(compiler::CodeFlags::JS) {
            return false;
        }
        let (dest, source) = (ins.a(), ins.d());
        if len != 2 || dest * 8 > MAX_SLOT_BYTES || source * 8 > MAX_SLOT_BYTES {
            return false;
        }
        let slow = self.slow(pc, len);
        let (call, itself, done) = (self.asm.label(), self.asm.label(), self.asm.label());
        self.asm.ld(RAX, BASE, source as i64 * 8);
        self.asm.tag(RDX, RAX);
        for tag in [LIST_HI, TUPLE_HI, STR_HI, DICT_HI] {
            self.asm.cmpi(RDX, tag);
            self.asm.jcc(Cond::E, call);
        }
        self.asm.cmpi(RDX, HEAP_HI);
        self.asm.jcc(Cond::B, slow);
        self.asm.payload(RSI, RAX);
        self.asm.ld(RDI, RSI, HDR_TY);
        self.asm.cmpi(RDI, self.input.generator as u64);
        self.asm.jcc(Cond::E, itself);
        self.asm.cmpi(RDI, self.input.range as u64);
        self.asm.jcc(Cond::Ne, slow);
        self.asm.bind(call);
        let helper: unsafe extern "C" fn(*mut Thread, Value) -> u64 = get_iter;
        self.call_published(pc, len, helper as usize, &[Arg::Reg(RAX)], Some(dest), true);
        self.asm.jmp(done);
        self.asm.bind(itself);
        self.asm.st(RAX, BASE, dest as i64 * 8);
        self.asm.bind(done);
        true
    }

    /// `ITER_NEXT_LIST` or, with `tuple`, `ITER_NEXT_TUPLE`: the next item of an exact list
    /// or tuple iterator.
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
        self.asm.ld(RSI, RCX, SEQ_SOURCE);
        self.asm.cmpi(RSI, NONE);
        self.asm.jcc(Cond::E, next);
        self.asm.ld(RDI, RCX, SEQ_INDEX);
        self.asm.alui(Alu::Cmp, RDI, -1);
        self.asm.jcc(Cond::E, next);
        self.asm.payload(R8, RSI);
        self.asm
            .cmpm(RDI, R8, if tuple { TUPLE_LEN } else { LIST_LEN });
        self.asm.jcc(Cond::Ae, end);
        if tuple {
            self.asm.lea(R10, R8, TUPLE_ITEMS);
        } else {
            self.asm.ld(R10, R8, LIST_ITEMS);
        }
        let item = self.asm.mi(R10, RDI, Scale::S8, 0);
        self.asm.e(|e| e.mov_rm(X, R9, item));
        self.asm.alui(Alu::Add, RDI, 1);
        self.asm.st(RDI, RCX, SEQ_INDEX);
        self.asm.st(R9, BASE, dest);
        self.asm.jmp(taken);
        // Past the end: the iterator records its exhaustion (no barrier: `None` is no
        // reference).
        let section = core::mem::replace(&mut self.asm.section, Section::Cold);
        self.asm.bind(end);
        self.asm.imm(R11, NONE);
        self.asm.st(R11, RCX, SEQ_SOURCE);
        self.asm.jmp(next);
        self.asm.section = section;
        true
    }

    /// `ITER_NEXT_STR`: the next character of a str iterator over an exact, inline,
    /// one-byte-wide string, as the runtime's shared one-character string; anything else
    /// takes the generic step.
    fn iter_str(&mut self, pc: usize, len: usize, ins: Ins) -> bool {
        let Some((target, dest)) = self.iter_target(pc, len, ins) else {
            return false;
        };
        let slow = self.slow(pc, len);
        let taken = self.taken(pc, target);
        let next = self.pcs[pc + len];
        let (end, typed) = (self.asm.label(), self.asm.label());
        if !self.load(RAX, Operand::R(ins.b())) {
            return false;
        }
        self.asm.tag(RCX, RAX);
        self.asm.cmpi(RCX, HEAP_HI);
        self.asm.jcc(Cond::B, slow);
        self.asm.payload(RCX, RAX);
        self.asm.ld(RDX, RCX, HDR_TY);
        let (ascii, wide) = self.input.str_iterators;
        self.asm.cmpi(RDX, ascii as u64);
        self.asm.jcc(Cond::E, typed);
        self.asm.cmpi(RDX, wide as u64);
        self.asm.jcc(Cond::Ne, slow);
        self.asm.bind(typed);
        self.asm.ld(RSI, RCX, SEQ_SOURCE);
        self.asm.cmpi(RSI, NONE);
        self.asm.jcc(Cond::E, next);
        self.asm.ld(RDI, RCX, SEQ_INDEX);
        self.asm.alui(Alu::Cmp, RDI, -1);
        self.asm.jcc(Cond::E, next);
        self.asm.tag(R8, RSI);
        self.asm.cmpi(R8, STR_HI);
        self.asm.jcc(Cond::Ne, slow);
        self.asm.payload(R8, RSI);
        self.one_byte_wide(R8, R9, slow);
        self.asm.cmpm(RDI, R8, STR_LENGTH);
        self.asm.jcc(Cond::Ae, end);
        let byte = self.asm.mi(R8, RDI, Scale::S1, STR_DATA);
        self.asm.e(|e| e.movzx_rm(W, R12, Ext::Byte, byte));
        self.latin1(R12, R10, slow);
        self.asm.alui(Alu::Add, RDI, 1);
        self.asm.st(RDI, RCX, SEQ_INDEX);
        self.asm.st(R10, BASE, dest);
        self.asm.jmp(taken);
        // Past the end: the iterator drops its string (no barrier: `None` is no reference).
        let section = core::mem::replace(&mut self.asm.section, Section::Cold);
        self.asm.bind(end);
        self.asm.imm(R11, NONE);
        self.asm.st(R11, RCX, SEQ_SOURCE);
        self.asm.jmp(next);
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
        self.asm.ld(RSI, RCX, RANGE_CURRENT);
        self.asm.ld(RDI, RCX, RANGE_STEP);
        self.asm.ld(R8, RCX, RANGE_REMAINING);
        for value in [RSI, RDI, R8] {
            self.asm.tag(R9, value);
            self.asm.cmpi(R9, INT_HI);
            self.asm.jcc(Cond::Ne, slow);
        }
        // The remaining count, shifted to the top: negative takes the generic step, zero is
        // exhaustion (nothing changes).
        self.asm.mov(R9, R8);
        self.asm.shift(Shift::Shl, R9, 17);
        self.asm.test(R9);
        self.asm.jcc(Cond::S, slow);
        self.asm.jcc(Cond::E, next);
        self.asm.mov(R10, RSI);
        self.asm.shift(Shift::Shl, R10, 17);
        self.asm.mov(R12, RDI);
        self.asm.shift(Shift::Shl, R12, 17);
        self.asm.alu(Alu::Add, R10, R12);
        self.asm.jcc(Cond::O, slow);
        self.asm.shift(Shift::Shr, R10, 17);
        self.asm.int_tag(R10);
        self.asm.st(R10, RCX, RANGE_CURRENT);
        // A positive immediate count minus one never borrows into the tag.
        self.asm.alui(Alu::Sub, R8, 1);
        self.asm.st(R8, RCX, RANGE_REMAINING);
        self.asm.st(RSI, BASE, dest);
        self.asm.jmp(taken);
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
        // rcx = the object.
        self.asm.ldb(RDX, RCX, GEN_STATE);
        self.asm.cmpi32(RDX, u32::from(GEN_FINISHED));
        self.asm.jcc(Cond::E, next);
        self.asm.cmpi32(RDX, u32::from(GEN_SUSPENDED));
        self.asm.jcc(Cond::A, slow);
        let flags = vm::generator::INFO_ITER_RESUMER;
        self.resume_gen(pc, len, ins.a(), flags, None, slow);
        true
    }

    /// Resume a direct async-for delegate under the VM's site certificate.
    fn async_next(&mut self, pc: usize, len: usize, ins: Ins) -> bool {
        let Some(fusion) = async_fusion(self.input, pc, len, ins) else { return false };
        if (ins.a() + 1) * 8 > MAX_SLOT_BYTES
            || (self.input.code.framesize() + abi::FRAME_HEADER_SLOTS) * 8 >= 1 << 24
        {
            return false;
        }
        let slow = self.slow(pc, len);
        self.asm.cmpm32(TH, TH_POLL, 0);
        self.asm.jcc(Cond::Ne, slow);
        self.asm.imm(R11, fusion as u64);
        self.asm.ldb(RDX, R11, 0);
        self.asm.cmpi32(RDX, 1);
        self.asm.jcc(Cond::Ne, slow);
        if !self.iterator_of(ins.b(), self.input.async_generator, slow) {
            return false;
        }
        self.asm.ldb(RDX, RCX, GEN_STATE);
        self.asm.cmpi32(RDX, u32::from(GEN_SUSPENDED));
        self.asm.jcc(Cond::A, slow);
        self.asm.ld32(RDX, RCX, GEN_FLAGS);
        let hooks = vm::generator::ASYNC_HOOKS_INITED;
        self.asm.e(|e| e.alu_ri(Alu::And, W, RDX, (hooks | vm::generator::ASYNC_RUNNING) as i32));
        self.asm.cmpi32(RDX, hooks);
        self.asm.jcc(Cond::Ne, slow);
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
        self.asm.cmpm32(TH, TH_POLL, 0);
        self.asm.jcc(Cond::Ne, slow);
        self.asm.ld(RAX, BASE, delegate as i64 * 8);
        self.asm.tag(RCX, RAX);
        self.asm.cmpi(RCX, HEAP_HI);
        self.asm.jcc(Cond::B, slow);
        self.asm.payload(RCX, RAX);
        self.asm.ld(RDX, RCX, HDR_TY);
        self.asm.cmpi(RDX, self.input.generator as u64);
        self.asm.jcc(Cond::Ne, sequence);
        self.asm.ldb(RDX, RCX, GEN_STATE);
        self.asm.cmpi32(RDX, u32::from(GEN_SUSPENDED));
        self.asm.jcc(Cond::E, resume);
        self.asm.cmpi32(RDX, u32::from(GEN_FINISHED));
        self.asm.jcc(Cond::E, finished);
        self.asm.cmpi32(RDX, u32::from(GEN_RUNNING));
        self.asm.jcc(Cond::E, slow);
        // Created: only `None` may be sent.
        self.asm.ld(R8, BASE, sent as i64 * 8);
        self.asm.cmpi(R8, NONE);
        self.asm.jcc(Cond::Ne, slow);
        self.asm.bind(resume);
        self.resume_gen(pc, len, dest, 0, Some(sent), slow);
        self.asm.bind(finished);
        self.asm.imm(R8, NONE);
        self.asm.st(R8, BASE, dest as i64 * 8);
        self.asm.jmp(taken);
        // `yield from` a list or tuple with nothing sent (rdx = the iterator's type).
        self.asm.bind(sequence);
        self.asm.ld(R8, BASE, sent as i64 * 8);
        self.asm.cmpi(R8, NONE);
        self.asm.jcc(Cond::Ne, slow);
        self.asm.cmpi(RDX, self.input.list_iterator as u64);
        self.asm.jcc(Cond::E, typed);
        self.asm.cmpi(RDX, self.input.tuple_iterator as u64);
        self.asm.jcc(Cond::Ne, slow);
        self.asm.bind(typed);
        self.asm.ld(RSI, RCX, SEQ_SOURCE);
        self.asm.cmpi(RSI, NONE);
        self.asm.jcc(Cond::E, exhausted);
        self.asm.ld(RDI, RCX, SEQ_INDEX);
        self.asm.alui(Alu::Cmp, RDI, -1);
        self.asm.jcc(Cond::E, exhausted);
        self.asm.payload(R8, RSI);
        self.asm.cmpi(RDX, self.input.list_iterator as u64);
        self.asm.jcc(Cond::Ne, tuple);
        self.asm.ld(R11, R8, LIST_LEN);
        self.asm.ld(R10, R8, LIST_ITEMS);
        self.asm.jmp(have);
        self.asm.bind(tuple);
        self.asm.ld(R11, R8, TUPLE_LEN);
        self.asm.lea(R10, R8, TUPLE_ITEMS);
        self.asm.bind(have);
        self.asm.alu(Alu::Cmp, RDI, R11);
        self.asm.jcc(Cond::Ae, end);
        let item = self.asm.mi(R10, RDI, Scale::S8, 0);
        self.asm.e(|e| e.mov_rm(X, R9, item));
        self.asm.alui(Alu::Add, RDI, 1);
        self.asm.st(RDI, RCX, SEQ_INDEX);
        self.asm.st(R9, BASE, dest as i64 * 8);
        self.asm.jmp(next);
        // Past the end: the iterator records its exhaustion (no barrier: `None` is no
        // reference); `R[A] = None` and the jump.
        let section = core::mem::replace(&mut self.asm.section, Section::Cold);
        self.asm.bind(end);
        self.asm.imm(R11, NONE);
        self.asm.st(R11, RCX, SEQ_SOURCE);
        self.asm.bind(exhausted);
        self.asm.imm(R9, NONE);
        self.asm.st(R9, BASE, dest as i64 * 8);
        self.asm.jmp(taken);
        self.asm.section = section;
        true
    }

    /// The resume of the created or suspended exact generator in `rcx` by the instruction at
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
        self.asm.ld32(RSI, RCX, GEN_IMAGE_TOP);
        self.asm.cmpi32(RSI, vm::generator::LEAF_SLOTS as u32);
        self.asm.jcc(Cond::A, slow);
        // r8 = the new frame's BASE above this frame's top; r9 = its end.
        self.asm.ld32(RDI, RCX, GEN_NSLOTS);
        self.asm.lea(R8, BASE, top);
        let end = self
            .asm
            .mi(R8, RDI, Scale::S8, (abi::FRAME_HEADER_SLOTS * 8) as i64);
        self.asm.e(|e| e.lea(X, R9, end));
        self.asm.cmpm(R9, TH, TH_STACK_END);
        self.asm.jcc(Cond::A, slow);
        self.asm.ld32(R10, TH, TH_DEPTH);
        self.asm.cmpm_w(R10, TH, TH_LIMIT);
        self.asm.jcc(Cond::Ae, slow);
        self.asm.e(|e| e.alu_ri(Alu::Add, W, R10, 1));
        self.asm.st32(R10, TH, TH_DEPTH);
        if flags == vm::generator::INFO_AITER_RESUMER {
            // Initialize the skipped delegation temporaries at SEND's live top.
            self.asm.imm(RDX, NONE);
            self.asm.st(RDX, BASE, (ret_dst - 1) as i64 * 8);
            self.asm.st(RDX, BASE, ret_dst as i64 * 8);
            self.asm.ld32(RDX, RCX, GEN_FLAGS);
            self.asm.e(|e| e.alu_ri(Alu::Or, W, RDX, vm::generator::ASYNC_RUNNING as i32));
            self.asm.st32(RDX, RCX, GEN_FLAGS);
        }
        // The image's initialised prefix.
        self.asm.test(RSI);
        self.asm.jcc(Cond::E, copied);
        self.asm.lea(R10, RCX, GEN_IMAGE);
        self.asm.mov(R11, R8);
        self.asm.bind(copy);
        self.asm.ld(RDX, R10, 0);
        self.asm.st(RDX, R11, 0);
        self.asm.alui(Alu::Add, R10, 8);
        self.asm.alui(Alu::Add, R11, 8);
        self.asm.alui(Alu::Sub, RSI, 1);
        self.asm.jcc(Cond::Ne, copy);
        self.asm.bind(copied);
        // The sent value (`None` from `next()`).
        self.asm.ld32(RSI, RCX, GEN_SEND_SLOT);
        self.asm.cmpi32(RSI, vm::generator::NO_SEND_SLOT);
        self.asm.jcc(Cond::E, no_send);
        match sent {
            Some(sent) => self.asm.ld(RDX, BASE, sent as i64 * 8),
            None => self.asm.imm(RDX, NONE),
        }
        let sent = self.asm.mi(R8, RSI, Scale::S8, 0);
        self.asm.e(|e| e.mov_mr(X, sent, RDX));
        self.asm.bind(no_send);
        // The header: caller, return word (after the X word, `GEN` kind), function, info.
        self.asm.st(BASE, R8, CALLER_BASE);
        self.asm.lea(RDX, KBASE, self.delta(pc + len));
        self.asm.alui(Alu::Or, RDX, RET_GEN);
        self.asm.st(RDX, R8, RET);
        self.asm.ld(R10, RCX, GEN_FUNC);
        self.asm.st(R10, R8, FUNC);
        let info = FrameInfo::new(ret_dst as u16, flags, 0)
            .to_value()
            .to_bits();
        self.asm.imm(RDX, info);
        self.asm.st(RDX, R8, INFO);
        // The object's handled-exception entry on top of the thread's stack.
        self.asm.lea(RSI, RCX, GEN_EXC);
        self.asm.ld(RDX, TH, TH_EXC_TOP);
        self.asm.st(RDX, RSI, EXC_PREVIOUS);
        self.asm.st(RSI, TH, TH_EXC_TOP);
        // The high-water mark: the frame's top.
        self.asm
            .lea(R9, R9, -((abi::FRAME_HEADER_SLOTS * 8) as i64));
        self.asm.cmpm(R9, TH, TH_HIGH_WATER);
        self.asm.jcc(Cond::Be, high);
        self.asm.st(R9, TH, TH_HIGH_WATER);
        self.asm.bind(high);
        let state = self.asm.m(RCX, GEN_STATE);
        self.asm.e(|e| e.mov_mi8(state, GEN_RUNNING));
        // The resume point: the function's entry word plus the object's pc.
        self.asm.ld32(RSI, RCX, GEN_PC);
        self.asm.payload(R10, R10);
        self.asm.ld(RAX, R10, FUNC_KBASE);
        self.asm.ld(RAX, RAX, K_ENTRY);
        let resume = self.asm.mi(RAX, RSI, Scale::S4, 0);
        self.asm.e(|e| e.lea(X, RAX, resume));
        self.asm.mov(BASE, R8);
        self.asm.jmp(self.to_transfer);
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
        // rcx = the object (slot 0); esi = the frame's info flags, exactly none, the
        // iterator's or the call's.
        self.asm.ld(RCX, BASE, 0);
        self.asm.payload(RCX, RCX);
        self.asm.ld(RDX, BASE, INFO);
        self.asm.mov(RSI, RDX);
        self.asm.shift(Shift::Shr, RSI, 16);
        self.asm.e(|e| e.movzx_rr(W, RSI, Ext::Word, RSI));
        if plan.async_for {
            self.asm.cmpi32(RSI, vm::generator::INFO_AITER_RESUMER.into());
            self.asm.jcc(Cond::Ne, slow);
        } else {
            self.asm.cmpi32(RSI, iterating);
            self.asm.jcc(Cond::E, resumer);
            self.asm.cmpi32(RSI, calling);
            self.asm.jcc(Cond::E, resumer);
            self.asm.e(|e| e.test_rr(W, RSI, RSI));
            self.asm.jcc(Cond::Ne, slow);
        }
        self.asm.bind(resumer);
        self.asm.ld(R8, RCX, GEN_FRAME);
        self.asm.cmpi(R8, NONE);
        self.asm.jcc(Cond::Ne, slow);
        self.asm.ldb(R8, RCX, HDR_GC);
        self.asm.e(|e| e.test_ri(W, R8, GC_WATCH));
        self.asm.jcc(Cond::Ne, slow);
        if plan.needs_registration {
            self.asm.ld32(R8, RCX, GEN_FLAGS);
            let registered = vm::generator::FINALIZER_REGISTERED as i32;
            self.asm.e(|e| e.test_ri(W, R8, registered));
            self.asm.jcc(Cond::E, slow);
        }
        for slot in 0..plan.live {
            self.asm.ld(R8, BASE, slot as i64 * 8);
            self.asm.st(R8, RCX, GEN_IMAGE + slot as i64 * 8);
        }
        for (field, value) in [
            (GEN_IMAGE_TOP, plan.live),
            (GEN_PC, plan.resume),
            (GEN_YIELD_PC, pc),
            (GEN_SEND_SLOT, ins.b()),
        ] {
            let at = self.asm.m(RCX, field);
            self.asm.e(|e| e.mov_mi(W, at, value as i32));
        }
        let state = self.asm.m(RCX, GEN_STATE);
        self.asm.e(|e| e.mov_mi8(state, GEN_SUSPENDED));
        self.asm.lea(R8, RCX, GEN_EXC);
        self.asm.ld(R9, R8, EXC_PREVIOUS);
        self.asm.st(R9, TH, TH_EXC_TOP);
        let previous = self.asm.m(R8, EXC_PREVIOUS);
        self.asm.e(|e| e.mov_mi(X, previous, 0));
        // The delivery: the value to the resumer's destination, its frame becomes BASE.
        self.asm.bump(TH, TH_DEPTH, -1);
        self.asm.ld(RAX, BASE, ins.a() as i64 * 8);
        self.asm.ld(R8, BASE, RET);
        self.asm.alui(Alu::And, R8, !3);
        self.asm.ld(R9, BASE, CALLER_BASE);
        self.asm.e(|e| e.movzx_rr(W, RDI, Ext::Word, RDX));
        let slot = self.asm.mi(R9, RDI, Scale::S8, 0);
        self.asm.e(|e| e.mov_mr(X, slot, RAX));
        self.asm.mov(BASE, R9);
        if plan.async_for {
            self.asm.ld32(RDX, RCX, GEN_FLAGS);
            self.asm.e(|e| e.alu_ri(Alu::And, W, RDX, !vm::generator::ASYNC_RUNNING as i32));
            self.asm.st32(RDX, RCX, GEN_FLAGS);
            let displacement = self.asm.m(R8, -4);
            self.asm.e(|e| e.movsxd_rm(R10, displacement));
            let body = self.asm.mi(R8, R10, Scale::S4, 0);
            self.asm.e(|e| e.lea(X, RAX, body));
            self.asm.jmp(self.to_transfer);
            return true;
        }
        self.asm.cmpi32(RSI, iterating);
        self.asm.jcc(Cond::E, iter);
        // After a `SEND` or the call.
        self.asm.mov(RAX, R8);
        self.asm.jmp(self.to_transfer);
        // The loop body (the `ITER_NEXT_GEN`'s jump from the return word), then the
        // consumer's safepoint: its loop's hot counter at the body and the poll.
        self.asm.bind(iter);
        let displacement = self.asm.m(R8, -4);
        self.asm.e(|e| e.movsxd_rm(R10, displacement));
        let body = self.asm.mi(R8, R10, Scale::S4, 0);
        self.asm.e(|e| e.lea(X, RAX, body));
        if self.input.counters {
            self.asm.ld(RDX, BASE, FUNC);
            self.asm.payload(RDX, RDX);
            self.asm.ld(RDX, RDX, FUNC_KBASE);
            self.asm.ld32(RDI, RDX, K_HOT_MASK);
            self.asm.mov(RSI, RAX);
            self.asm.shift(Shift::Shr, RSI, 2);
            self.asm.alu(Alu::And, RSI, RDI);
            self.asm.ld(RDX, RDX, K_HOT);
            let counter = self.asm.mi(RDX, RSI, Scale::S2, 0);
            self.asm.e(|e| e.lea(X, RDX, counter));
            self.asm.ldh(RDI, RDX, 0);
            self.asm.mov(R10, RDI);
            self.asm.e(|e| e.alu_ri(Alu::Sub, W, R10, 1));
            self.asm.sth(R10, RDX, 0);
            self.asm.cmpi32(RDI, 1);
            self.asm.jcc(Cond::E, service);
        }
        self.asm.cmpm32(TH, TH_POLL, 0);
        self.asm.jcc(Cond::Ne, service);
        self.asm.jmp(self.to_transfer);
        // The safepoint publishes the consumer's `ITER_NEXT_GEN` (the latch, two words before
        // the return word) and services the trip and the poll.
        let section = core::mem::replace(&mut self.asm.section, Section::Cold);
        self.asm.bind(service);
        self.asm.mov(RDI, SHARED);
        self.asm.mov(RSI, TH);
        self.asm.lea(RDX, R8, -8);
        self.asm.mov(RCX, BASE);
        self.asm.mov(R8, RAX);
        self.asm.call_far(Far::Service);
        self.asm.test(RAX);
        self.asm.jcc(Cond::Ne, self.to_leave);
        self.asm.ld(RAX, TH, TH_PC);
        self.asm.jmp(self.to_transfer);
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
        self.asm.ld(RCX, TH, TH_EXC_TOP);
        self.asm.ld(RDX, RCX, EXC_OWNER);
        self.asm.test(RDX);
        self.asm.jcc(Cond::E, store);
        let gc = self.asm.m(RDX, HDR_GC);
        self.asm.e(|e| e.test_mi8(gc, GC_WATCH as u8));
        self.asm.jcc(Cond::Ne, slow);
        self.asm.bind(store);
        self.asm.ld(R8, BASE, source as i64 * 8);
        if enter {
            self.asm.ld(RAX, RCX, EXC_VALUE);
        }
        self.asm.st(R8, RCX, EXC_VALUE);
        if enter {
            self.asm.st(RAX, BASE, dest as i64 * 8);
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
        self.asm.ld(RAX, KBASE, ins.b() as i64 * 8);
        self.asm.ld(R10, KBASE, ins.c() as i64 * 8);
        let args = [Arg::Reg(RAX), Arg::Reg(R10)];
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
        self.asm.ld(RAX, BASE, ins.b() as i64 * 8);
        self.asm.ld(R10, BASE, ins.c() as i64 * 8);
        let helper: unsafe extern "C" fn(*mut Thread, Value, Value) -> u64 = exc_match;
        let args = [Arg::Reg(RAX), Arg::Reg(R10)];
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
        self.asm.ld(RSI, BASE, source as i64 * 8);
        self.asm.tag(RAX, RSI);
        self.asm.cmpi(RAX, HEAP_HI);
        self.asm.jcc(Cond::Ne, general);
        self.asm.payload(RAX, RSI);
        self.asm.ldb(RAX, RAX, HDR_KIND);
        self.asm.cmpi32(RAX, ObjKind::DictIter as u32);
        self.asm.jcc(Cond::Ne, general);
        self.asm.mov(RDI, TH);
        self.asm.lea(RDX, BASE, ins.a() as i64 * 8);
        match row {
            Some((first, 2)) => self.asm.lea(RCX, BASE, first as i64 * 8),
            _ => self.asm.imm(RCX, 0),
        }
        let leaf: unsafe extern "C" fn(*mut Thread, Value, *mut Value, *mut Value) -> u64 =
            dict_leaf;
        self.asm.imm(R11, (leaf as usize) as u64);
        self.asm.e(|e| e.call_r(R11));
        self.asm.cmpi(RAX, ITER_ITEM);
        self.asm.jcc(Cond::E, taken);
        if let Some(past) = past {
            self.asm.cmpi(RAX, ITER_ROW);
            self.asm.jcc(Cond::E, past);
        }
        self.asm.cmpi(RAX, ITER_MISS);
        self.asm.jcc(Cond::Ne, self.pcs[pc + len]);
        self.asm.bind(general);
        self.publish(pc);
        self.asm.mov(RDI, TH);
        self.asm.ld(RSI, BASE, source as i64 * 8);
        self.asm.lea(RDX, BASE, ins.a() as i64 * 8);
        if let Some((first, count)) = row {
            self.asm.lea(RCX, BASE, first as i64 * 8);
            self.asm.imm(R8, count as u64);
        } else {
            self.asm.imm(RCX, 0);
            self.asm.imm(R8, 0);
        }
        let helper: unsafe extern "C" fn(*mut Thread, Value, *mut Value, *mut Value, usize) -> u64 =
            iter_native;
        self.asm.imm(R11, (helper as usize) as u64);
        self.asm.e(|e| e.call_r(R11));
        self.asm.cmpi(RAX, Value::ERR.to_bits());
        self.asm.jcc(Cond::E, raise);
        self.asm.cmpi(RAX, ITER_MISS);
        self.asm.jcc(Cond::E, slow);
        self.asm.unless_allowed(off);
        self.asm.cmpi(RAX, ITER_ITEM);
        self.asm.jcc(Cond::E, taken);
        if let Some(past) = past {
            self.asm.cmpi(RAX, ITER_ROW);
            self.asm.jcc(Cond::E, past);
        }
        // Exhausted: the next instruction. A step that switched the tier off continues in
        // the interpreter where the outcome leads.
        let section = core::mem::replace(&mut self.asm.section, Section::Cold);
        self.asm.bind(off);
        self.asm.mov(RCX, RAX);
        self.asm.lea(RAX, KBASE, self.delta(pc + len));
        self.asm.cmpi(RCX, ITER_EXHAUSTED);
        self.asm.jcc(Cond::E, self.to_continue);
        self.asm.lea(RAX, KBASE, self.delta(target));
        self.asm.cmpi(RCX, ITER_ITEM);
        self.asm.jcc(Cond::E, self.to_continue);
        self.asm.lea(RAX, KBASE, self.delta(target + 1));
        self.asm.jmp(self.to_continue);
        self.asm.section = section;
        true
    }

    /// Branches to `slow` unless the execution copy still holds the opcode byte the code at
    /// `pc` was compiled from (a site requickened to another plan may reuse its record's
    /// fields with another meaning). A site that is also a re-entry point carries an anchor
    /// byte: the byte the anchor saved decides ([`anchored_byte`], out of line).
    fn exec_guard(&mut self, pc: usize, slow: Label) {
        let Some(&byte) = self.input.exec.get(pc) else {
            return;
        };
        let (ok, anchored) = (self.asm.label(), self.asm.label());
        self.asm.lea(RSI, KBASE, self.delta(pc));
        self.asm.ldb(RAX, RSI, 0);
        self.asm.cmpi32(RAX, u32::from(byte));
        self.asm.jcc(Cond::Ne, anchored);
        self.asm.bind(ok);
        let section = core::mem::replace(&mut self.asm.section, Section::Cold);
        self.asm.bind(anchored);
        let jloop = i32::from(vm::jit_api::JLOOP);
        self.asm.e(|e| e.alu_ri(Alu::Sub, W, RAX, jloop));
        self.asm
            .cmpi32(RAX, u32::from(vm::jit_api::JBASE - vm::jit_api::JLOOP));
        self.asm.jcc(Cond::A, slow);
        self.asm.mov(RDI, TH);
        let helper: unsafe extern "C" fn(*mut Thread, *const Ins) -> u64 = anchored_byte;
        self.asm.imm(R11, (helper as usize) as u64);
        self.asm.e(|e| e.call_r(R11));
        self.asm.cmpi(RAX, u64::from(byte));
        self.asm.jcc(Cond::Ne, slow);
        self.asm.jmp(ok);
        self.asm.section = section;
    }

    /// The common guards of a native call site at `site` (`r9`): the execution byte, the
    /// value in `R[cached_slot]` (left in `r10`) is the cached one, and the plan is `aux`.
    fn native_site(&mut self, pc: usize, site: u64, cached_slot: usize, aux: u32, slow: Label) {
        self.exec_guard(pc, slow);
        self.asm.imm(R9, site);
        self.asm.ld(R10, BASE, cached_slot as i64 * 8);
        self.asm.cmpm(R10, R9, SITE_CACHED);
        self.asm.jcc(Cond::Ne, slow);
        self.asm.cmpm32(R9, SITE_AUX, aux);
        self.asm.jcc(Cond::Ne, slow);
    }

    /// The typed entry (ADR 0184) of the cached native `callee` (live in `r10`), called with
    /// the `count` values from slot `first` when its definition word is still the one
    /// compiled for and each value's tag fits the sig's kind (converted exactly, as the trace
    /// recorder does); the boxed result to `R[dest]`, then `done`. Any other case continues at
    /// the code emitted after this, the generic call, with the callee (`R[window - 2]`) back
    /// in `r10`. `false` (nothing emitted) when the callee has no typed entry for this call.
    #[allow(clippy::too_many_arguments, reason = "the call window's parts")]
    fn typed_native(
        &mut self,
        pc: usize,
        len: usize,
        callee: Value,
        receiver_guarded: bool,
        window: usize,
        first: usize,
        count: usize,
        dest: usize,
        done: Label,
    ) -> bool {
        const ARG_GPRS: [Gpr; 6] = [RDI, RSI, RDX, RCX, R8, R9];
        const ARG_XMMS: [Xmm; 8] = [
            Xmm::XMM0,
            Xmm::XMM1,
            Xmm::XMM2,
            Xmm::XMM3,
            Xmm::XMM4,
            Xmm::XMM5,
            Xmm::XMM6,
            Xmm::XMM7,
        ];
        let (number, back) = (Xmm::XMM14, Xmm::XMM15);
        let Some((def, sig)) = typed_target(callee, count, receiver_guarded) else {
            return false;
        };
        if (first + count) * 8 > MAX_SLOT_BYTES {
            return false;
        }
        let generic = self.asm.label();
        // The definition word: a library close may replace it.
        self.asm.payload(RAX, R10);
        self.asm.ld(RAX, RAX, NATIVE_DEF);
        self.asm.cmpi(RAX, core::ptr::from_ref(def).addr() as u64);
        self.asm.jcc(Cond::Ne, generic);
        let python_ints = def.typed_window.is_some_and(|window| window.python_ints);
        let (mut gprs, mut fprs) = (usize::from(sig.thread), 0);
        for (index, &kind) in sig.args.iter().enumerate() {
            self.asm.ld(RAX, BASE, (first + index) as i64 * 8);
            match kind {
                SigArg::Value => {
                    self.asm.mov(ARG_GPRS[gprs], RAX);
                    gprs += 1;
                }
                SigArg::Bool => {
                    self.asm.tag(R11, RAX);
                    self.asm.e(|e| e.alu_ri(Alu::Cmp, X, R11, BOOL_HI as i32));
                    self.asm.jcc(Cond::Ne, generic);
                    self.asm.mov(ARG_GPRS[gprs], RAX);
                    self.asm.alui(Alu::And, ARG_GPRS[gprs], 1);
                    gprs += 1;
                }
                SigArg::F64 | SigArg::F32 => {
                    let double = ARG_XMMS[fprs];
                    fprs += 1;
                    self.load_double(RAX, double, generic);
                    if kind == SigArg::F32 {
                        self.asm.e(|e| e.cvtsd2ss_rr(double, double));
                    }
                }
                _ => {
                    let (low, high) = int_range(kind).unwrap_or((i64::MIN, i64::MAX));
                    self.asm.tag(R11, RAX);
                    self.asm.e(|e| e.alu_ri(Alu::Cmp, X, R11, INT_HI as i32));
                    if python_ints {
                        self.asm.jcc(Cond::Ne, generic);
                        self.asm.sext(RAX, RAX);
                    } else {
                        let (int, have) = (self.asm.label(), self.asm.label());
                        self.asm.jcc(Cond::E, int);
                        self.asm.jcc(Cond::A, generic);
                        // Accept a float that round-trips exactly (NaN is unordered;
                        // an out-of-range value converts to i64::MIN but won't round-trip).
                        self.asm.e(|e| e.movq_xr(number, RAX));
                        self.asm.e(|e| e.cvttsd2si_rr(X, RAX, number));
                        self.asm.e(|e| e.cvtsi2sd_rr(X, back, RAX));
                        self.asm.e(|e| e.ucomisd_rr(number, back));
                        self.asm.jcc(Cond::P, generic);
                        self.asm.jcc(Cond::Ne, generic);
                        self.asm.jmp(have);
                        self.asm.bind(int);
                        self.asm.sext(RAX, RAX);
                        self.asm.bind(have);
                    }
                    if low != i64::MIN {
                        self.asm.cmpi(RAX, low as u64);
                        self.asm.jcc(Cond::L, generic);
                    }
                    if high != i64::MAX {
                        self.asm.cmpi(RAX, high as u64);
                        self.asm.jcc(Cond::G, generic);
                    }
                    self.asm.mov(ARG_GPRS[gprs], RAX);
                    gprs += 1;
                }
            }
        }
        if sig.thread {
            self.asm.mov(RDI, TH);
        }
        let quiet = crate::helpers::typed::quiet(sig);
        if !quiet {
            self.publish(pc);
        }
        self.asm.imm(R11, sig.entry.addr() as u64);
        self.asm.e(|e| e.call_r(R11));
        let (raise, off) = (self.to_raise, self.asm.label());
        if sig.throws() {
            self.asm.cmpi(RAX, Value::ERR.to_bits());
            self.asm.jcc(Cond::E, raise);
        }
        if sig.effects.contains(SigEffects::CALLBACKS) {
            // A callback's exception stays pending while the entry returns.
            self.asm.ld(RCX, TH, TH_EXC);
            self.asm.cmpi(RCX, NONE);
            self.asm.jcc(Cond::Ne, raise);
        }
        self.box_c_result(sig.ret);
        self.asm.st(RAX, BASE, dest as i64 * 8);
        if !quiet {
            self.asm.unless_allowed(off);
        }
        self.asm.jmp(done);
        let section = core::mem::replace(&mut self.asm.section, Section::Cold);
        self.asm.bind(off);
        self.asm.lea(RAX, KBASE, self.delta(pc + len));
        self.asm.jmp(self.to_continue);
        self.asm.section = section;
        self.asm.bind(generic);
        self.asm.ld(R10, BASE, (window as i64 - 2) * 8);
        true
    }

    /// The leaf body (`MethodDef::as_leaf`, ADR 0223) of the cached native `callee` (live in
    /// `r10`), called through [`leaf_window`] with the `count` values from slot `first` when
    /// its definition word is still the one compiled for; the helper checks the receiver and
    /// the declared argument kinds and declines before running anything. The result to
    /// `R[dest]`, then `done`. A decline continues at the code emitted after this, the generic
    /// call, with the callee (`R[window - 2]`) back in `r10`. `false` (nothing emitted) when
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
        let generic = self.asm.label();
        // The definition word: a library close may replace it.
        self.asm.payload(RAX, R10);
        self.asm.ld(RAX, RAX, NATIVE_DEF);
        self.asm.cmpi(RAX, core::ptr::from_ref(def).addr() as u64);
        self.asm.jcc(Cond::Ne, generic);
        let quiet = leaf_quiet(def);
        if !quiet {
            self.publish(pc);
        }
        self.asm.mov(RDI, TH);
        self.asm.mov(RSI, R10);
        self.asm.lea(RDX, BASE, first as i64 * 8);
        self.asm.imm(RCX, count as u64);
        let helper: unsafe extern "C" fn(*mut Thread, Value, *const Value, usize) -> u64 = leaf_window;
        self.call_leaf(helper as *const ());
        self.asm.cmpi(RAX, UNBOUND);
        self.asm.jcc(Cond::E, generic);
        let (raise, off) = (self.to_raise, self.asm.label());
        if def.leaf.is_some_and(|leaf| leaf.effects.contains(SigEffects::THROWS)) {
            self.asm.cmpi(RAX, Value::ERR.to_bits());
            self.asm.jcc(Cond::E, raise);
        }
        self.asm.st(RAX, BASE, dest as i64 * 8);
        if !quiet {
            self.asm.unless_allowed(off);
        }
        self.asm.jmp(done);
        let section = core::mem::replace(&mut self.asm.section, Section::Cold);
        self.asm.bind(off);
        self.asm.lea(RAX, KBASE, self.delta(pc + len));
        self.asm.jmp(self.to_continue);
        self.asm.section = section;
        self.asm.bind(generic);
        // A decline's call clobbered the callee register the generic call reads.
        self.asm.ld(R10, BASE, (window as i64 - 2) * 8);
        true
    }

    /// The `Value` of a typed entry's C result `ret` (in `rax`/`xmm0`) into `rax`, boxed as
    /// jit-ir.md §6.3 says (`Void` is `undefined` in JS code, `None` elsewhere). Clobbers
    /// `rcx`, `rdx`, `rsi`, `r11` and `xmm15`, which the call clobbered.
    fn box_c_result(&mut self, ret: SigRet) {
        match ret {
            SigRet::Value => {}
            SigRet::Void => {
                let js = self.input.code.has_flags(compiler::CodeFlags::JS);
                self.asm.imm(RAX, if js { UNDEFINED } else { NONE });
            }
            SigRet::Bool => {
                self.asm.e(|e| e.alu_ri(Alu::And, W, RAX, 1));
                self.asm
                    .pooled(FALSE, |e, mem| e.alu_rm(Alu::Or, X, RAX, mem));
            }
            SigRet::I8 | SigRet::I16 | SigRet::I32 | SigRet::U8 | SigRet::U16 | SigRet::U32 => {
                self.asm.e(|e| match ret {
                    SigRet::I8 => e.movsx_rr(X, RAX, Ext::Byte, RAX),
                    SigRet::I16 => e.movsx_rr(X, RAX, Ext::Word, RAX),
                    SigRet::I32 => e.movsxd_rr(RAX, RAX),
                    SigRet::U8 => e.movzx_rr(W, RAX, Ext::Byte, RAX),
                    SigRet::U16 => e.movzx_rr(W, RAX, Ext::Word, RAX),
                    _ => e.mov_rr(W, RAX, RAX),
                });
                self.asm.payload(RAX, RAX);
                self.asm.int_tag(RAX);
            }
            SigRet::I64 | SigRet::U64 | SigRet::Ptr => {
                // The nearest float's bits in r11, replaced by the immediate's (rcx) when the
                // value is in the immediate range (ZF).
                if ret == SigRet::I64 {
                    self.asm.e(|e| e.cvtsi2sd_rr(X, XMM0, RAX));
                } else {
                    // `cvtsi2sd` is signed: a value with the top bit set converts as the
                    // halved value (its low bit kept, for rounding) doubled.
                    self.asm.mov(RDX, RAX);
                    self.asm.shift(Shift::Shr, RDX, 1);
                    self.asm.mov(RCX, RAX);
                    self.asm.alui(Alu::And, RCX, 1);
                    self.asm.alu(Alu::Or, RDX, RCX);
                    self.asm.mov(RCX, RAX);
                    self.asm.test(RAX);
                    self.asm.e(|e| e.cmov_rr(Cond::S, X, RCX, RDX));
                    self.asm.e(|e| e.cvtsi2sd_rr(X, XMM0, RCX));
                    self.asm.e(|e| e.movq_rx(RDX, XMM0));
                    self.asm.e(|e| e.alu_rr(Alu::Xor, W, RSI, RSI));
                    self.asm.test(RAX);
                    self.asm.e(|e| e.cmov_rr(Cond::S, X, RSI, RDX));
                    self.asm.e(|e| e.movq_xr(Xmm::XMM15, RSI));
                    self.asm.e(|e| e.sse_rr(SseOp::Add, XMM0, Xmm::XMM15));
                }
                self.asm.e(|e| e.movq_rx(R11, XMM0));
                // The immediate: `payload << 17`, its tag or-ed in low and rotated to the top.
                self.asm.mov(RCX, RAX);
                self.asm.shift(Shift::Shl, RCX, 17);
                self.asm.alui(Alu::Or, RCX, 0x1fff1);
                self.asm.shift(Shift::Ror, RCX, 17);
                self.asm.mov(RDX, RAX);
                if ret == SigRet::I64 {
                    self.asm.shift(Shift::Shl, RDX, 17);
                    self.asm.shift(Shift::Sar, RDX, 17);
                    self.asm.alu(Alu::Cmp, RDX, RAX);
                } else {
                    self.asm.shift(Shift::Shr, RDX, 46);
                    self.asm.test(RDX);
                }
                self.asm.e(|e| e.cmov_rr(Cond::E, X, R11, RCX));
                self.asm.mov(RAX, R11);
            }
            SigRet::F32 | SigRet::F64 => {
                if ret == SigRet::F32 {
                    self.asm.e(|e| e.cvtss2sd_rr(XMM0, XMM0));
                }
                // A NaN becomes `Value::from_f64`'s: its sign over the quiet NaN.
                self.asm.e(|e| e.movq_rx(RAX, XMM0));
                self.asm.mov(RCX, RAX);
                self.asm.shift(Shift::Shr, RCX, 63);
                self.asm.shift(Shift::Shl, RCX, 63);
                self.asm.imm(RDX, 0x7ff8_0000_0000_0000);
                self.asm.alu(Alu::Or, RCX, RDX);
                self.asm.e(|e| e.ucomisd_rr(XMM0, XMM0));
                self.asm.e(|e| e.cmov_rr(Cond::P, X, RAX, RCX));
            }
        }
    }

    fn job_yield<const CALL: bool>(&mut self, slot: usize, (at, live, ins): (u32, u32, Ins), slow: Label) {
        self.asm.mov(RDI, TH);
        self.asm.mov(RSI, BASE);
        self.asm.ld(RDX, BASE, slot as i64 * 8);
        self.asm.imm(RCX, u64::from(at));
        self.asm.imm(R8, u64::from(live));
        self.asm.imm(R9, u64::from(ins.bits()));
        self.call_leaf(vm::generator::try_job_yield::<CALL> as *const ());
        self.asm.test(RAX);
        self.asm.jcc(Cond::E, slow);
        self.asm.jmp(self.to_transfer);
    }

    /// `CALL_METHOD_NATIVE`: under the site's live guards the cached native body is called
    /// directly as the interpreter's fast path does, with the instruction published;
    /// `list.append` on an exact list appends ([`Self::append`]).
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
        self.native_site(pc, site, window - 2, aux, slow);
        if append {
            self.asm.ld(RAX, BASE, window as i64 * 8);
            self.asm.ld(R10, BASE, (window as i64 + 1) * 8);
            self.append(pc, len, slow, Some(dest));
            self.asm.imm(RAX, NONE);
            self.asm.st(RAX, BASE, dest as i64 * 8);
            return true;
        }
        let no_self = aux == vm::jit_api::AUX_NO_SELF;
        if no_self {
            self.asm.imm(R11, NO_SELF);
            self.asm.cmpm(R11, BASE, window as i64 * 8);
            self.asm.jcc(Cond::Ne, slow);
            self.asm.cmpm32(R9, SITE_VERSION, vm::quicken::POISON);
            self.asm.jcc(Cond::E, slow);
        } else {
            if !self.heap_version(window, slow, true) {
                return false;
            }
            self.asm.cmpm_w(RDI, R9, SITE_VERSION);
            self.asm.jcc(Cond::Ne, slow);
        }
        if !no_self && let Some((leaf, def)) = array_target(cached) {
            self.asm.cmpi(R10, cached.to_bits());
            self.asm.jcc(Cond::Ne, slow);
            self.asm.payload(RAX, R10);
            self.asm.ld(RAX, RAX, NATIVE_DEF);
            self.asm.cmpi(RAX, core::ptr::from_ref(def).addr() as u64);
            self.asm.jcc(Cond::Ne, slow);
            self.asm.mov(RDI, TH);
            self.asm.imm(RSI, leaf as u64);
            self.asm.lea(RDX, BASE, window as i64 * 8);
            self.asm.imm(RCX, count as u64);
            self.call_leaf(array_window as *const ());
            self.asm.cmpi(RAX, UNBOUND);
            self.asm.jcc(Cond::E, slow);
            self.asm.st(RAX, BASE, dest as i64 * 8);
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
            self.asm.mov(RDI, TH);
            self.asm.imm(RSI, site);
            self.asm.lea(RDX, BASE, window as i64 * 8);
            self.asm.imm(RCX, count as u64);
            let leaf: unsafe extern "C" fn(*mut Thread, *const CallCache, *const Value, usize) -> u64 =
                vm::jit_api::method_leaf_site;
            self.call_leaf(leaf as *const ());
            self.asm.cmpi(RAX, UNBOUND);
            self.asm.jcc(Cond::E, decline);
            self.asm.st(RAX, BASE, dest as i64 * 8);
            self.asm.jmp(done);
            self.asm.bind(decline);
            // The call clobbered the callee register the typed entry reads.
            self.asm.ld(R10, BASE, (window as i64 - 2) * 8);
        }
        let (first, nargs) = if no_self {
            (window + 1, count)
        } else {
            (window, count + 1)
        };
        self.typed_native(pc, len, cached, !no_self, window, first, nargs, dest, done);
        self.leaf_native(pc, len, cached, window, first, nargs, dest, done);
        self.publish(pc);
        self.asm.mov(RDI, TH);
        self.asm.imm(RSI, site);
        // A `NoSelf` window's arguments start after the empty receiver slot.
        if no_self {
            self.asm.lea(RDX, BASE, (window as i64 + 1) * 8);
            self.asm.imm(RCX, count as u64);
        } else {
            self.asm.lea(RDX, BASE, window as i64 * 8);
            self.asm.imm(RCX, (count + 1) as u64);
        }
        let native: unsafe extern "C" fn(*mut Thread, *const CallCache, *const Value, usize) -> u64 =
            vm::jit_api::native_method_site;
        self.asm.imm(R11, (native as usize) as u64);
        self.asm.e(|e| e.call_r(R11));
        self.finish_call(pc, len, Some(dest), true);
        self.asm.bind(done);
        true
    }

    /// The `CALL_METHOD_LEAF` leaf `leaf` as machine code, after [`Self::call_native_method`]'s
    /// guards (site in `r9`; for a receiver leaf, the receiver in `rax` and its address in
    /// `rdx`): the answer to `R[dest]`, then `done`. Whatever the Rust leaf
    /// (`MethodLeaf::run_leaf`, `MathLeaf::run`) would decline, and the cases it answers that
    /// this code leaves to it, go to `rust`, with nothing changed. The rounding functions need
    /// SSE4.1 (`roundsd`); without it nothing is emitted for them.
    fn method_leaf(&mut self, leaf: CompiledLeaf, window: usize, dest: usize, rust: Label, done: Label) {
        let mode = match leaf {
            CompiledLeaf::Floor => Some(Round::Floor),
            CompiledLeaf::Ceil => Some(Round::Ceil),
            CompiledLeaf::Trunc | CompiledLeaf::Round => Some(Round::Trunc),
            _ => None,
        };
        let sse41 = CpuFeatures::detect().sse41();
        if mode.is_some() && sse41.is_none() {
            return;
        }
        let (arg, dest) = ((window as i64 + 1) * 8, dest as i64 * 8);
        if let Some(id) = leaf.math_id() {
            let byte = self.asm.m(R9, SITE_MATH_LEAF);
            self.asm.e(|e| e.alu_mi8(Alu::Cmp, byte, id));
            self.asm.jcc(Cond::Ne, rust);
            self.asm.ld(RAX, BASE, arg);
        }
        self.asm.tag(RCX, RAX);
        let section = self.asm.section;
        match leaf {
            CompiledLeaf::ArrayPush => {
                // `JS_LOCKED`, growth, a length past 2^32 - 2 and a store that needs the
                // barrier decline; a sorting list too (its writes mark it modified).
                self.asm.cmpi(RCX, LIST_HI);
                self.asm.jcc(Cond::Ne, rust);
                self.asm.testm32(RDX, HDR_AUX, LIST_JS_LOCKED);
                self.asm.jcc(Cond::Ne, rust);
                let sorting = self.asm.m(RDX, LIST_SORTING);
                self.asm.e(|e| e.alu_mi8(Alu::Cmp, sorting, 0));
                self.asm.jcc(Cond::Ne, rust);
                self.asm.ld(RDI, RDX, LIST_LEN);
                self.asm.cmpm(RDI, RDX, LIST_CAP);
                self.asm.jcc(Cond::Ae, rust);
                self.asm.lea(RCX, RDI, 1);
                self.asm.mov(R8, RCX);
                self.asm.shift(Shift::Shr, R8, 32);
                self.asm.jcc(Cond::Ne, rust);
                self.asm.ld(R8, BASE, arg);
                self.asm.guard_indexed_store(RDX, R8, RDI, R9, rust);
                self.asm.ld(R9, RDX, LIST_ITEMS);
                let item = self.asm.mi(R9, RDI, Scale::S8, 0);
                self.asm.e(|e| e.mov_mr(X, item, R8));
                self.asm.st(RCX, RDX, LIST_LEN);
                self.asm.int_tag(RCX);
            }
            CompiledLeaf::ArrayPop => {
                let empty = self.asm.label();
                self.asm.cmpi(RCX, LIST_HI);
                self.asm.jcc(Cond::Ne, rust);
                self.asm.testm32(RDX, HDR_AUX, LIST_JS_LOCKED | LIST_JS_HOLES);
                self.asm.jcc(Cond::Ne, rust);
                let sorting = self.asm.m(RDX, LIST_SORTING);
                self.asm.e(|e| e.alu_mi8(Alu::Cmp, sorting, 0));
                self.asm.jcc(Cond::Ne, rust);
                self.asm.ld(RDI, RDX, LIST_LEN);
                self.asm.test(RDI);
                self.asm.jcc(Cond::E, empty);
                self.asm.alui(Alu::Sub, RDI, 1);
                self.asm.ld(R9, RDX, LIST_ITEMS);
                let item = self.asm.mi(R9, RDI, Scale::S8, 0);
                self.asm.e(|e| e.mov_rm(X, RCX, item));
                self.asm.st(RDI, RDX, LIST_LEN);
                self.asm.section = Section::Cold;
                self.asm.bind(empty);
                self.asm.imm(RCX, UNDEFINED);
                self.asm.st(RCX, BASE, dest);
                self.asm.jmp(done);
                self.asm.section = section;
            }
            CompiledLeaf::StringCharCodeAt => {
                // Inline one-byte text and an immediate int index; out of range is NaN.
                let nan = self.asm.label();
                self.asm.cmpi(RCX, STR_HI);
                self.asm.jcc(Cond::Ne, rust);
                self.asm.ld(R8, BASE, arg);
                self.asm.tag(RCX, R8);
                self.asm.cmpi(RCX, INT_HI);
                self.asm.jcc(Cond::Ne, rust);
                self.asm.testm32(RDX, STR_STATE, STR_WIDE | Str::PREFIX_FLAG);
                self.asm.jcc(Cond::Ne, rust);
                self.asm.sext(RCX, R8);
                self.asm.cmpm(RCX, RDX, STR_LENGTH);
                self.asm.jcc(Cond::Ae, nan);
                let unit = self.asm.mi(RDX, RCX, Scale::S1, STR_DATA);
                self.asm.e(|e| e.movzx_rm(W, RCX, Ext::Byte, unit));
                self.asm.int_tag(RCX);
                self.asm.section = Section::Cold;
                self.asm.bind(nan);
                self.asm.imm(RCX, NAN);
                self.asm.st(RCX, BASE, dest);
                self.asm.jmp(done);
                self.asm.section = section;
            }
            CompiledLeaf::Floor | CompiledLeaf::Ceil | CompiledLeaf::Trunc | CompiledLeaf::Round => {
                let (Some(mode), Some(sse41)) = (mode, sse41) else { return };
                // An int is its own answer; a float rounds, then boxes as `integral_value`
                // does: an int below 2^46 in magnitude unless -0, else the double.
                let (int, float, zero, boxed) =
                    (self.asm.label(), self.asm.label(), self.asm.label(), self.asm.label());
                self.asm.cmpi(RCX, INT_HI);
                self.asm.jcc(Cond::E, int);
                self.asm.jcc(Cond::A, rust);
                self.asm.e(|e| e.movq_xr(XMM0, RAX));
                if leaf == CompiledLeaf::Round {
                    // `x` when integral (an infinity too), else `floor(x)`, plus one when the
                    // (exact) fraction is at least 0.5, with `x`'s sign or-ed in: that turns
                    // the +0 of an `x` in [-0.5, 0) into -0 and leaves every other answer
                    // (negative or NaN when `x` is) as it was.
                    let (fraction, low, have) = (self.asm.label(), self.asm.label(), self.asm.label());
                    self.asm.e(|e| e.roundsd_rr(sse41, XMM1, XMM0, mode as u8));
                    self.asm.e(|e| e.ucomisd_rr(XMM1, XMM0));
                    self.asm.jcc(Cond::P, fraction);
                    self.asm.jcc(Cond::E, have);
                    self.asm.bind(fraction);
                    self.asm.e(|e| e.roundsd_rr(sse41, XMM1, XMM0, Round::Floor as u8));
                    self.asm.e(|e| e.movq_rx(RCX, XMM1));
                    self.asm.e(|e| e.sse_rr(SseOp::Sub, XMM0, XMM1));
                    self.asm.imm(R8, 0.5_f64.to_bits());
                    self.asm.e(|e| e.movq_xr(XMM1, R8));
                    self.asm.e(|e| e.ucomisd_rr(XMM0, XMM1));
                    self.asm.jcc(Cond::B, low);
                    self.asm.e(|e| e.movq_xr(XMM0, RCX));
                    self.asm.imm(R8, 1.0_f64.to_bits());
                    self.asm.e(|e| e.movq_xr(XMM1, R8));
                    self.asm.e(|e| e.sse_rr(SseOp::Add, XMM0, XMM1));
                    self.asm.e(|e| e.movq_rx(RCX, XMM0));
                    self.asm.bind(low);
                    self.asm.mov(R8, RAX);
                    self.asm.shift(Shift::Shr, R8, 63);
                    self.asm.shift(Shift::Shl, R8, 63);
                    self.asm.alu(Alu::Or, RCX, R8);
                    self.asm.e(|e| e.movq_xr(XMM0, RCX));
                    self.asm.bind(have);
                } else {
                    self.asm.e(|e| e.roundsd_rr(sse41, XMM0, XMM0, mode as u8));
                }
                // NaN and what overflows convert to i64::MIN, which stays negative under
                // `neg`; |i| < 2^46 is exact.
                self.asm.e(|e| e.cvttsd2si_rr(X, RCX, XMM0));
                self.asm.test(RCX);
                self.asm.jcc(Cond::E, zero);
                self.asm.mov(R8, RCX);
                self.asm.e(|e| e.neg_r(X, R8));
                self.asm.e(|e| e.cmov_rr(Cond::L, X, R8, RCX));
                self.asm.shift(Shift::Shr, R8, 46);
                self.asm.jcc(Cond::Ne, float);
                self.asm.bind(boxed);
                self.box_signed(RCX);
                self.asm.st(RCX, BASE, dest);
                self.asm.jmp(done);
                self.asm.bind(int);
                self.asm.st(RAX, BASE, dest);
                self.asm.jmp(done);
                self.asm.section = Section::Cold;
                // A zero is the int 0 only as +0; -0 stays a double.
                self.asm.bind(zero);
                self.asm.e(|e| e.movq_rx(RCX, XMM0));
                self.asm.test(RCX);
                self.asm.jcc(Cond::E, boxed);
                self.asm.st(RCX, BASE, dest);
                self.asm.jmp(done);
                self.asm.bind(float);
                self.asm.e(|e| e.movq_rx(RCX, XMM0));
                self.asm.st(RCX, BASE, dest);
                self.asm.jmp(done);
                self.asm.section = section;
                return;
            }
            CompiledLeaf::Sign => {
                // Both zeros and NaNs keep their bits; other Numbers select a signed unit.
                let (double, sign, preserve, store) =
                    (self.asm.label(), self.asm.label(), self.asm.label(), self.asm.label());
                self.asm.cmpi(RCX, INT_HI);
                self.asm.jcc(Cond::Ne, double);
                self.asm.sext(R8, RAX);
                self.asm.cmpi(R8, 0);
                self.asm.jcc(Cond::E, preserve);
                self.asm.jmp(sign);
                self.asm.bind(double);
                self.asm.jcc(Cond::A, rust);
                self.asm.mov(R8, RAX);
                self.asm.mov(RCX, RAX);
                self.asm.shift(Shift::Shl, RCX, 1);
                self.asm.jcc(Cond::E, preserve);
                self.asm.imm(RDX, f64::INFINITY.to_bits() << 1);
                self.asm.alu(Alu::Cmp, RCX, RDX);
                self.asm.jcc(Cond::A, preserve);
                self.asm.bind(sign);
                self.asm.imm(RCX, Value::int(1).unwrap().to_bits());
                self.asm.imm(RDX, Value::int(-1).unwrap().to_bits());
                self.asm.cmpi(R8, 0);
                self.asm.e(|e| e.cmov_rr(Cond::L, X, RCX, RDX));
                self.asm.jmp(store);
                self.asm.bind(preserve);
                self.asm.mov(RCX, RAX);
                self.asm.bind(store);
            }
            CompiledLeaf::Abs => {
                // An int's magnitude (2^46 does not fit: the Rust leaf boxes it); a double
                // with its sign bit cleared (NaN becomes the positive canonical NaN).
                let double = self.asm.label();
                self.asm.cmpi(RCX, INT_HI);
                self.asm.jcc(Cond::Ne, double);
                self.asm.sext(R8, RAX);
                self.asm.mov(RCX, R8);
                self.asm.e(|e| e.neg_r(X, RCX));
                self.asm.e(|e| e.cmov_rr(Cond::L, X, RCX, R8));
                self.asm.e(|e| e.bt_ri(X, RCX, 46));
                self.asm.jcc(Cond::B, rust);
                self.asm.int_tag(RCX);
                self.asm.st(RCX, BASE, dest);
                self.asm.jmp(done);
                self.asm.bind(double);
                self.asm.jcc(Cond::A, rust);
                self.asm.mov(RCX, RAX);
                self.asm.shift(Shift::Shl, RCX, 1);
                self.asm.shift(Shift::Shr, RCX, 1);
            }
            CompiledLeaf::Sqrt => {
                let (double, have) = (self.asm.label(), self.asm.label());
                self.asm.cmpi(RCX, INT_HI);
                self.asm.jcc(Cond::Ne, double);
                self.asm.sext(R8, RAX);
                self.asm.e(|e| e.cvtsi2sd_rr(X, XMM0, R8));
                self.asm.bind(have);
                self.asm.e(|e| e.sse_rr(SseOp::Sqrt, XMM0, XMM0));
                self.asm.section = Section::Cold;
                self.asm.bind(double);
                self.asm.jcc(Cond::A, rust);
                self.asm.e(|e| e.movq_xr(XMM0, RAX));
                self.asm.jmp(have);
                self.asm.section = section;
                self.asm.e(|e| e.movq_rx(RCX, XMM0));
            }
            CompiledLeaf::Min | CompiledLeaf::Max => {
                // Two ints: the lesser or greater one. Else two numbers as doubles: NaN if
                // either is (the positive canonical one); equal ones (±0) combine their
                // sign bits (-0 < +0); else `minsd`/`maxsd`.
                let max = leaf == CompiledLeaf::Max;
                let (mixed, nan, differ, store) =
                    (self.asm.label(), self.asm.label(), self.asm.label(), self.asm.label());
                self.asm.ld(R8, BASE, arg + 8);
                self.asm.cmpi(RCX, INT_HI);
                self.asm.jcc(Cond::Ne, mixed);
                self.asm.tag(RDI, R8);
                self.asm.cmpi(RDI, INT_HI);
                self.asm.jcc(Cond::Ne, mixed);
                self.asm.sext(RSI, RAX);
                self.asm.sext(RDI, R8);
                self.asm.alu(Alu::Cmp, RSI, RDI);
                self.asm.mov(RCX, R8);
                let pick = if max { Cond::G } else { Cond::L };
                self.asm.e(|e| e.cmov_rr(pick, X, RCX, RAX));
                self.asm.jmp(store);
                self.asm.bind(mixed);
                self.load_double(RAX, XMM0, rust);
                self.load_double(R8, XMM1, rust);
                self.asm.e(|e| e.ucomisd_rr(XMM0, XMM1));
                self.asm.jcc(Cond::P, nan);
                self.asm.jcc(Cond::Ne, differ);
                self.asm.e(|e| e.movq_rx(RCX, XMM0));
                self.asm.e(|e| e.movq_rx(RSI, XMM1));
                self.asm.alu(if max { Alu::And } else { Alu::Or }, RCX, RSI);
                self.asm.jmp(store);
                self.asm.bind(differ);
                self.asm.e(|e| e.sse_rr(if max { SseOp::Max } else { SseOp::Min }, XMM0, XMM1));
                self.asm.e(|e| e.movq_rx(RCX, XMM0));
                self.asm.bind(store);
                self.asm.section = Section::Cold;
                self.asm.bind(nan);
                self.asm.imm(RCX, NAN);
                self.asm.st(RCX, BASE, dest);
                self.asm.jmp(done);
                self.asm.section = section;
            }
        }
        self.asm.st(RCX, BASE, dest);
        self.asm.jmp(done);
    }

    /// Boxes the signed integer in `reg`, which fits the immediate range: its payload
    /// shifted up, the int tag or-ed in low and rotated to the top.
    fn box_signed(&mut self, reg: Gpr) {
        self.asm.shift(Shift::Shl, reg, 17);
        const _: () = assert!(INT_HI == 0x1fff1, "the int tag or-ed in below");
        self.asm.alui(Alu::Or, reg, 0x1fff1);
        self.asm.shift(Shift::Ror, reg, 17);
    }

    /// `CALL_NATIVE` of a cached builtin function (the `NATIVE_FUNCTION`, `len` and `ord`
    /// plans) under the site's live guards: `len` of an exact str, list or tuple and `ord` of
    /// a one-character, one-byte-wide exact str inline, else `native_cached` with the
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
        self.native_site(pc, site, window - 2, aux, slow);
        self.asm.cmpm32(R9, SITE_VERSION, vm::quicken::POISON);
        self.asm.jcc(Cond::E, slow);
        if aux == vm::jit_api::NATIVE_JS_PRIVATE && count == 3 {
            self.private_read(window, dest, slow);
            return true;
        }
        let (call, done) = (self.asm.label(), self.asm.label());
        if isinstance && count == 2 {
            self.isinstance(window, dest, call, done);
        }
        if aux == vm::jit_api::NATIVE_JS_PRIVATE && count == 4 {
            self.private_write(window, dest, call, done);
        }
        if (aux == length || aux == ordinal) && count == 1 {
            let have = self.asm.label();
            self.asm.ld(RAX, BASE, window as i64 * 8);
            self.asm.tag(RDX, RAX);
            self.asm.payload(RSI, RAX);
            self.asm.cmpi(RDX, STR_HI);
            if aux == length {
                let (not_str, not_list) = (self.asm.label(), self.asm.label());
                self.asm.jcc(Cond::Ne, not_str);
                self.asm.ld(RDI, RSI, STR_LENGTH);
                self.asm.jmp(have);
                self.asm.bind(not_str);
                self.asm.cmpi(RDX, LIST_HI);
                self.asm.jcc(Cond::Ne, not_list);
                self.asm.ld(RDI, RSI, LIST_LEN);
                self.asm.jmp(have);
                self.asm.bind(not_list);
                self.asm.cmpi(RDX, TUPLE_HI);
                self.asm.jcc(Cond::Ne, call);
                self.asm.ld(RDI, RSI, TUPLE_LEN);
            } else {
                self.asm.jcc(Cond::Ne, call);
                self.asm.ld(RDI, RSI, STR_LENGTH);
                self.asm.cmpi(RDI, 1);
                self.asm.jcc(Cond::Ne, call);
                self.one_byte_wide(RSI, R8, call);
                self.asm.ldb(RDI, RSI, STR_DATA);
            }
            self.asm.bind(have);
            // A length or code point is far below 2**46: the immediate int's tag on top.
            self.asm.int_tag(RDI);
            self.asm.st(RDI, BASE, dest as i64 * 8);
            self.asm.jmp(done);
        }
        self.asm.bind(call);
        if aux == vm::jit_api::NATIVE_FUNCTION {
            self.typed_native(pc, len, cached, false, window, window, count, dest, done);
            self.leaf_native(pc, len, cached, window, window, count, dest, done);
        }
        let native: unsafe extern "C" fn(*mut Thread, Value, *const Value, usize, u32) -> u64 =
            vm::jit_api::native_cached;
        let args = [
            Arg::Reg(R10),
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
    /// `call` with the callee back in `r10`.
    fn isinstance(&mut self, window: usize, dest: usize, call: Label, done: Label) {
        let (quick, answer) = (self.asm.label(), self.asm.label());
        self.asm.ld(RSI, BASE, window as i64 * 8);
        self.asm.ld(RDX, BASE, (window as i64 + 1) * 8);
        self.asm.tag(RAX, RSI);
        self.asm.cmpi(RAX, HEAP_HI);
        self.asm.jcc(Cond::Ne, quick);
        self.asm.tag(RAX, RDX);
        self.asm.cmpi(RAX, HEAP_HI);
        self.asm.jcc(Cond::Ne, quick);
        self.asm.payload(RCX, RSI);
        self.asm.payload(RAX, RDX);
        self.asm.cmpm(RAX, RCX, HDR_TY);
        self.asm.jcc(Cond::Ne, quick);
        self.asm.imm(RAX, TRUE);
        self.asm.bind(answer);
        self.asm.st(RAX, BASE, dest as i64 * 8);
        self.asm.jmp(done);
        let section = core::mem::replace(&mut self.asm.section, Section::Cold);
        self.asm.bind(quick);
        self.asm.mov(RDI, TH);
        let helper: unsafe extern "C" fn(*mut Thread, Value, Value) -> u64 =
            vm::jit_api::isinstance_cached;
        self.asm.imm(R11, (helper as usize) as u64);
        self.asm.e(|e| e.call_r(R11));
        self.asm.cmpi(RAX, Value::MISSING.to_bits());
        self.asm.jcc(Cond::Ne, answer);
        self.asm.ld(R10, BASE, (window as i64 - 2) * 8);
        self.asm.jmp(call);
        self.asm.section = section;
    }

    /// The `NATIVE_JS_PRIVATE` read of the three-value window at `window` into `R[dest]`:
    /// a private field or method, or a brand check, answered by `private_cached`; anything
    /// else (a private getter's frame, a failed check) runs the instruction at `slow`.
    fn private_read(&mut self, window: usize, dest: usize, slow: Label) {
        self.asm.lea(RDI, BASE, window as i64 * 8);
        let helper: unsafe extern "C" fn(*const Value) -> u64 = vm::jit_api::private_cached;
        self.asm.imm(R11, (helper as usize) as u64);
        self.asm.e(|e| e.call_r(R11));
        self.asm.cmpi(RAX, Value::MISSING.to_bits());
        self.asm.jcc(Cond::E, slow);
        self.asm.st(RAX, BASE, dest as i64 * 8);
    }

    /// The `NATIVE_JS_PRIVATE` store or declaration of the four-value window at `window`, its
    /// result into `R[dest]` and then `done`: a field store or a field or method declaration
    /// answered by `private_write_cached` without publishing the frame; anything else (a
    /// record's heap value, a setter, a failed check) goes to `call`, the helper's published
    /// call, with the callee back in `r10`.
    fn private_write(&mut self, window: usize, dest: usize, call: Label, done: Label) {
        self.asm.mov(RDI, TH);
        self.asm.lea(RSI, BASE, window as i64 * 8);
        let helper: unsafe extern "C" fn(*mut Thread, *const Value) -> u64 =
            vm::jit_api::private_write_cached;
        self.asm.imm(R11, (helper as usize) as u64);
        self.asm.e(|e| e.call_r(R11));
        self.asm.cmpi(RAX, Value::MISSING.to_bits());
        let miss = self.asm.label();
        self.asm.jcc(Cond::E, miss);
        self.asm.st(RAX, BASE, dest as i64 * 8);
        self.asm.jmp(done);
        self.asm.bind(miss);
        self.asm.ld(R10, BASE, (window as i64 - 2) * 8);
        self.asm.jmp(call);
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
        self.native_site(pc, address, if js { window } else { window - 2 }, site.aux, slow);
        if js {
            self.asm.ld(RAX, RSP, F_INTERP);
            self.asm.ld(RAX, RAX, INTERP_JS_NEW);
            self.asm.cmpm(RAX, BASE, (window as i64 - 2) * 8);
            self.asm.jcc(Cond::Ne, slow);
            self.asm.cmpm32(R9, SITE_VERSION, vm::quicken::POISON);
            self.asm.jcc(Cond::E, slow);
        }
        // The class (`r10`) at `r8`, its metatype at `rax`.
        self.asm.payload(R8, R10);
        self.asm.ld(RAX, R8, HDR_TY);
        self.asm.ld32(RCX, RAX, TYPE_VERSION);
        self.asm.cmpm_w(RCX, R9, SITE_VERSION);
        self.asm.jcc(Cond::Ne, slow);
        self.asm.ld32(RCX, R8, TYPE_VERSION);
        self.asm.cmpm_w(RCX, R9, SITE_CLASS_VERSION);
        self.asm.jcc(Cond::Ne, slow);
        self.asm.imm(R11, init.to_bits());
        self.asm.cmpm(R11, R9, SITE_INIT);
        self.asm.jcc(Cond::Ne, slow);
        // `__init__` (live: the current class holds it) takes exactly the arguments; its
        // frame fits the stack.
        self.asm.payload(R11, R11);
        self.asm.ld(RCX, R11, FUNC_KBASE);
        self.asm.ldh(RCX, RCX, K_ARITY);
        self.asm.cmpi32(RCX, (count + 1) as u32);
        self.asm.jcc(Cond::Ne, slow);
        self.asm.ld(RCX, R11, FUNC_CODE);
        if js {
            // A class version pins the initializer, not its code. A matching fast arity
            // already proves it linked, fixed positional, non-resumable and not JS_THIS.
            self.asm.cmpm32(R11, FUNC_VERSION, 0);
            self.asm.jcc(Cond::E, slow);
            self.asm.testm32(RCX, vm::code::Code::FLAGS_OFFSET as i64, compiler::CodeFlags::JS.bits());
            self.asm.jcc(Cond::E, slow);
        }
        self.asm.ld32(RCX, RCX, CODE_FRAMESIZE);
        let top = self.asm.mi(BASE, RCX, Scale::S8, frame);
        self.asm.e(|e| e.lea(X, RAX, top));
        self.asm.cmpm(RAX, TH, TH_STACK_END);
        self.asm.jcc(Cond::A, slow);
        self.asm.ld32(RCX, TH, TH_DEPTH);
        self.asm.cmpm_w(RCX, TH, TH_LIMIT);
        self.asm.jcc(Cond::Ae, slow);
        if let Some(plan) = new_plan(self.input, site) {
            // The class at `r8`: its plan's instance from the size-class cursor.
            let (helper, allocated) = (self.asm.label(), self.asm.label());
            self.asm.imm(R11, plan.addr() as u64);
            self.asm.ld32(RCX, R8, TYPE_VERSION);
            self.asm.cmpm_w(RCX, R11, NewPlan::VERSION_OFFSET as i64);
            self.asm.jcc(Cond::Ne, helper);
            self.asm.ld(RDX, R11, NewPlan::CURSOR_OFFSET as i64);
            self.asm.ld(RAX, RDX, gc::Cursor::TOP_OFFSET as i64);
            self.asm.cmpm(RAX, RDX, gc::Cursor::LIMIT_OFFSET as i64);
            self.asm.jcc(Cond::Ae, helper);
            self.asm.mov(RSI, RAX);
            let bytes = self.asm.m(R11, NewPlan::BYTES_OFFSET as i64);
            self.asm.e(|e| e.alu_rm(Alu::Add, X, RSI, bytes));
            self.asm.st(RSI, RDX, gc::Cursor::TOP_OFFSET as i64);
            for word in 0..2 {
                self.asm.ld(RSI, R11, (NewPlan::HEADER_OFFSET + 8 * word) as i64);
                self.asm.st(RSI, RAX, 8 * word as i64);
            }
            self.asm.pooled(HEAP_HI << 47, |e, mem| e.alu_rm(Alu::Or, X, RAX, mem));
            self.asm.bind(allocated);
            let section = core::mem::replace(&mut self.asm.section, Section::Cold);
            self.asm.bind(helper);
            let allocate: unsafe extern "C" fn(*mut Thread, Value, *const Value, usize, *const NewPlan) -> u64 =
                allocate_instance_planned;
            let args = [Arg::Reg(R10), Arg::Slot(first), Arg::Imm(count as u64), Arg::Imm(plan.addr() as u64)];
            self.call_published(pc, len, allocate as usize, &args, None, false);
            self.asm.jmp(allocated);
            self.asm.section = section;
        } else {
            let allocate: unsafe extern "C" fn(*mut Thread, Value, *const Value, usize) -> u64 =
                allocate_instance;
            let args = [Arg::Reg(R10), Arg::Slot(first), Arg::Imm(count as u64)];
            self.call_published(pc, len, allocate as usize, &args, None, false);
        }
        // The instance in `rax`; nothing below can collect before `__init__` runs.
        self.asm.bump(TH, TH_DEPTH, 1);
        for index in (0..count).rev() {
            self.asm.ld(RCX, BASE, (first + index) as i64 * 8);
            self.asm.st(RCX, BASE, (window + 3 + index) as i64 * 8);
        }
        self.asm.st(RAX, BASE, (window as i64 + 2) * 8);
        self.asm.st(RAX, BASE, (window as i64 - 3) * 8);
        self.asm.imm(RCX, NONE);
        self.asm.st(RCX, BASE, (window as i64 - 4) * 8);
        self.asm.lea(R9, BASE, (window as i64 + 2) * 8);
        self.asm.st(BASE, R9, CALLER_BASE);
        self.asm.lea(RSI, KBASE, self.delta(pc + len));
        self.asm.alui(Alu::Or, RSI, FrameKind::Cont as i32);
        self.asm.st(RSI, R9, RET);
        self.asm.imm(R11, init.to_bits());
        self.asm.st(R11, R9, FUNC);
        let flags = if js { vm::frame::CONT_JS_NEW } else { vm::frame::CONT_INIT };
        let info = FrameInfo::new(dest as u16, flags, 0)
            .to_value()
            .to_bits();
        self.asm.imm(R11, info);
        self.asm.st(R11, R9, INFO);
        self.asm.mov(BASE, R9);
        self.asm.imm(RDX, init.to_bits() & Value::PAYLOAD_MASK);
        self.enter_callee();
        true
    }

    /// `CALL`/`CALL_METHOD` (and their `PY_EXACT` forms) of an exact Python function taking
    /// exactly the window's values (its receiver arity when they start with a receiver), or
    /// a bound `method` of one, as the arm64 backend's.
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
                    self.asm.imm(R11, NO_SELF);
                    self.asm.cmpm(R11, BASE, window as i64 * 8);
                    self.asm.jcc(if no_self { Cond::Ne } else { Cond::E }, miss);
                }
                let with_this = method && !no_self;
                self.push_frame(pc, len, ins, window + usize::from(no_self), count + usize::from(with_this),
                    if with_this { K_RECEIVER_ARITY } else { K_ARITY }, miss, miss);
                cold = Some(core::mem::replace(&mut self.asm.section, Section::Cold));
                self.asm.bind(miss);
            }
            self.asm.lea(RDX, KBASE, self.delta(pc + len));
            self.asm.imm(RCX, u64::from(ins.bits()));
            self.asm.jump_linked(Far::JsCall(method));
            self.asm.jmp(slow);
            if let Some(section) = cold { self.asm.section = section; }
            return true;
        }
        let bound = self.asm.label();
        if method {
            let no_self = self.asm.label();
            self.asm.imm(R11, NO_SELF);
            self.asm.cmpm(R11, BASE, window as i64 * 8);
            self.asm.jcc(Cond::E, no_self);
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
    /// at `R[window]`; `bound` when the callee is no exact Python function (`rax` = the
    /// callee, `rcx` = its tag), `slow` unless its `arity` field ([`K_ARITY`], or
    /// [`K_RECEIVER_ARITY`] when the window starts with a receiver) is `nargs`.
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
        self.asm.ld(RAX, BASE, (ins.b() as i64 - 2) * 8);
        self.asm.tag(RCX, RAX);
        self.asm.cmpi(RCX, FUNC_HI);
        self.asm.jcc(Cond::Ne, bound);
        self.enter_frame(pc, len, ins, window, nargs, arity, slow, None);
    }

    /// The bound-`method` callee of [`Self::push_frame`] (`rax`, tag in `rcx`): its function
    /// must be an exact Python function taking the receiver and `given` arguments; `shift`:
    /// a plain window (arguments move up one slot), else a method window's `NoSelf` slot
    /// takes the receiver.
    fn push_bound(
        &mut self,
        pc: usize,
        len: usize,
        ins: Ins,
        given: usize,
        slow: Label,
        shift: bool,
    ) {
        self.asm.cmpi(RCX, HEAP_HI);
        self.asm.jcc(Cond::B, slow);
        self.asm.payload(RDX, RAX);
        self.asm.ldb(RSI, RDX, HDR_KIND);
        self.asm.cmpi32(RSI, ObjKind::BoundMethod as u32);
        self.asm.jcc(Cond::Ne, slow);
        self.asm.ld(R10, RDX, BoundMethod::RECEIVER_OFFSET as i64);
        self.asm.ld(RAX, RDX, BoundMethod::FUNCTION_OFFSET as i64);
        self.asm.tag(RCX, RAX);
        self.asm.cmpi(RCX, FUNC_HI);
        self.asm.jcc(Cond::Ne, slow);
        self.enter_frame(pc, len, ins, ins.b(), given + 1, K_RECEIVER_ARITY, slow, Some(shift));
    }

    /// The common frame push (`rax` = the exact function): the guard of its `arity` field
    /// (see [`Self::push_frame`]), the stack room a receiver shift writes into, the depth;
    /// then the receiver in `r10` (`receiver`: shifted in or into the slot), the header and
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
        self.asm.imm(RDX, Value::PAYLOAD_MASK);
        self.asm.alu(Alu::And, RDX, RAX);
        // The callee's `KBASE`, whose header holds its arities; `rdi` is free until the
        // depth check.
        self.asm.ld(RDI, RDX, FUNC_KBASE);
        let arity = self.asm.m(RDI, arity);
        // A frame holds at most 4095 arguments (`call`), so the count fits 16 bits.
        self.asm.e(|e| forms::cmp_rm16_imm16(e, RegMem::Mem(arity), nargs as u16));
        self.asm.jcc(Cond::Ne, slow);
        if receiver == Some(true) {
            self.asm.lea(R8, BASE, ((window + nargs) * 8) as i64);
            self.asm.cmpm(R8, TH, TH_STACK_END);
            self.asm.jcc(Cond::A, slow);
        }
        self.asm.ld32(RDI, TH, TH_DEPTH);
        self.asm.cmpm_w(RDI, TH, TH_LIMIT);
        self.asm.jcc(Cond::Ae, slow);
        self.asm.bump(TH, TH_DEPTH, 1);
        match receiver {
            None => {}
            Some(false) => self.asm.st(R10, BASE, window as i64 * 8),
            Some(true) => {
                for index in (1..nargs).rev() {
                    self.asm.ld(R8, BASE, (window + index - 1) as i64 * 8);
                    self.asm.st(R8, BASE, (window + index) as i64 * 8);
                }
                self.asm.st(R10, BASE, window as i64 * 8);
            }
        }
        // The header below the callee's window, addressed from the caller's BASE.
        let frame = window as i64 * 8;
        self.asm.st(BASE, BASE, frame + CALLER_BASE);
        self.asm.lea(R8, KBASE, self.delta(pc + len));
        self.asm.st(R8, BASE, frame + RET);
        self.asm.st(RAX, BASE, frame + FUNC);
        let info = FrameInfo::new(ins.a() as u16, 0, nargs as u32)
            .to_value()
            .to_bits();
        self.asm.imm(R8, info);
        self.asm.st(R8, BASE, frame + INFO);
        self.asm.lea(BASE, BASE, frame);
        self.enter_callee();
    }

    /// Enters the callee whose frame BASE now is and whose function's address is in `rdx`:
    /// its machine code from its `ENTER` when it has some and the tier is still allowed, else
    /// the interpreter at its word 0.
    fn enter_callee(&mut self) {
        self.asm.ld(KBASE, RDX, FUNC_KBASE);
        let (interpret, uncompiled) = (self.asm.label(), self.asm.label());
        self.asm.unless_allowed(interpret);
        // No machine code of this tier: the transfer enters a function-entry trace anchored
        // at word 0, else the interpreter runs the callee.
        self.asm.ld(R11, KBASE, K_BASELINE);
        self.asm.test(R11);
        self.asm.jcc(Cond::E, uncompiled);
        let entry = self.asm.m(R11, record_offsets::ENTRY as i64);
        self.asm.e(|e| e.jmp_m(entry));
        let section = core::mem::replace(&mut self.asm.section, Section::Cold);
        self.asm.bind(interpret);
        self.asm.ld(RAX, KBASE, K_ENTRY);
        self.asm.jmp(self.to_continue);
        self.asm.bind(uncompiled);
        self.asm.ld(RAX, KBASE, K_ENTRY);
        self.asm.jmp(self.to_transfer);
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
