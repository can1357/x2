//! Reference interpreter of the IR (jit-ir.md §3.3).
//!
//! It runs a trace over a frame of `Value` bits held in an [`Env`]'s memory and reports the
//! exit taken with the materialised slots. It is the oracle for optimisation passes and
//! backends, so it is exact about int overflow, Python floor division and modulo, IEEE floats
//! with `Value::from_f64` canonicalisation, and tag checks.
//!
//! On a trace after sinking (`sink_tags`), sunk allocations, stores and barriers do nothing and
//! exits materialise the sunk objects their snapshots restore (jit-ir.md §5.6). A snapshot's
//! generator markers are reported in [`Exit::generators`] with their image slots (jit-ir.md
//! §5.8).

use core::fmt;

use crate::ir::field::FieldKind;
use crate::ir::ops::{
    DictProbeKind, FPM_CEIL, FPM_F32, FPM_FLOOR, FPM_SQRT, FPM_TRUNC, SLOAD_INTS, TableProbeMatch, UNBOX_INTS,
    XLOAD_VALUE, XLOAD_WIDTH, conv_dst, conv_src,
};
use crate::ir::sunk::SunkTarget;
use crate::ir::types::{box_bits, canonical_f64, int_payload, int_raw, unbox_bits};
use crate::ir::{CallId, Field, FrameData, IrBuf, IrIns, IrOp, IrRef, IrType, REF_BIAS, SnapEntry};

/// A memory access width.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Width {
    /// One byte.
    W8,
    /// Two bytes.
    W16,
    /// Four bytes.
    W32,
    /// Eight bytes.
    W64,
}

impl Width {
    /// The width of `bytes` (1, 2, 4, otherwise 8).
    pub const fn of_bytes(bytes: u32) -> Self {
        match bytes {
            1 => Self::W8,
            2 => Self::W16,
            4 => Self::W32,
            _ => Self::W64,
        }
    }

    /// Width in bytes.
    pub const fn bytes(self) -> u32 {
        match self {
            Self::W8 => 1,
            Self::W16 => 2,
            Self::W32 => 4,
            Self::W64 => 8,
        }
    }
}

/// The world a trace runs in: memory (frame, thread, objects), allocation, helper calls and
/// the interpreter step behind `CALLG`.
pub trait Env {
    /// Reads `width` bytes at `addr`, zero-extended.
    fn load(&mut self, addr: u64, width: Width) -> u64;
    /// Writes the low `width` bytes of `bits` at `addr`.
    fn store(&mut self, addr: u64, width: Width, bits: u64);
    /// Reads an aligned 64-bit atomic word with relaxed ordering (plain in a serial memory model).
    fn load_atomic(&mut self, addr: u64) -> u64 {
        self.load(addr, Width::W64)
    }
    /// Writes an aligned 64-bit atomic word with relaxed ordering (plain in a serial memory model).
    fn store_atomic(&mut self, addr: u64, bits: u64) {
        self.store(addr, Width::W64, bits);
    }
    /// Allocates the shell for `op`, or returns zero on failure. `count` gives the number
    /// of tuple/list items or instance slots, or the iterator kind. `type_addr` identifies
    /// the instance class, string template, or prepared JS literal template (the environment
    /// allocates its compact dict with `count` inline None values), or the builtin cell
    /// class. The interpreter initializes iterator, cell and bound-method fields.
    fn alloc(&mut self, op: IrOp, type_addr: u64, count: u16) -> u64;
    /// Calls helper `id` with the IR arguments (raw register contents) and returns its result.
    fn call(&mut self, id: CallId, args: &[u64]) -> u64;
    /// Runs one interpreter instruction at word offset `pc` of the loop frame's code,
    /// publishing the next boundary in the thread's `pc`/`base` words.
    fn step(&mut self, pc: u32);
    /// The write barrier on `owner`.
    fn barrier(&mut self, owner: u64);
    /// Remembers the physical entry `index` of a list or dict. Environments not modelling
    /// partial tracing may conservatively remember the whole object.
    fn item_barrier(&mut self, owner: u64, _index: u64) {
        self.barrier(owner);
    }
}

/// Where the trace runs.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Config {
    /// Address of the loop frame's slot 0 (the `BASE` value).
    pub base: u64,
    /// Address of the thread (the `TH` value).
    pub th: u64,
    /// Back edges after which [`Outcome::Limit`] is returned.
    pub max_iterations: u64,
}

/// Why the trace left.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ExitKind {
    /// A guard failed.
    Guard,
    /// `ERRCHK` saw `Value::ERR`: the exit unwinds with the helper's exception pending.
    Raise,
    /// A trace without `LOOP` ran to its end and leaves through its last snapshot.
    End,
}

/// One restored slot of an exit.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct SlotValue {
    /// Slot relative to the loop BASE.
    pub slot: u32,
    /// The boxed value (with `big`: the raw 64-bit int).
    pub bits: u64,
    /// True when the slot already held the value (`NORESTORE`).
    pub norestore: bool,
    /// True for an `i64` entry (a wide Python int, jit-ir.md §2.1) outside the immediate
    /// range: `bits` is the raw value, which the runtime restores as a fresh big int.
    pub big: bool,
}

/// One inlined frame of an exit.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct FrameValue {
    /// The callee's BASE relative to the loop BASE.
    pub base_slot: u32,
    /// The callee function's `Value` bits.
    pub function: u64,
    /// The caller register receiving the result.
    pub ret_dst: u16,
    /// Word offset of the caller's resume pc.
    pub resume: u32,
    /// `FrameInfo` flags.
    pub flags: u16,
    /// Argument count.
    pub nargs: u16,
}

/// A generator marker of an exit's snapshot (jit-ir.md §5.8): the generator whose image the
/// exit writes, and those image slots.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct GenValue {
    /// The generator object's `Value` bits.
    pub object: u64,
    /// Word offset of the consumer's `ITER_NEXT`, re-executed after the exit.
    pub resume: u32,
    /// The live image top at the snapshot pc.
    pub image_top: u16,
    /// The image slots the exit writes, in map order.
    pub slots: Vec<SlotValue>,
}

/// The exit a run took.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Exit {
    /// How it left.
    pub kind: ExitKind,
    /// The snapshot (= exit number).
    pub snapno: u32,
    /// The instruction that failed (the trace's next ref for `End`).
    pub at: IrRef,
    /// The resume pc of the snapshot.
    pub pc: u32,
    /// True for a `SNAP_SYNC` snapshot: nothing is restored.
    pub sync: bool,
    /// The snapshot's frame-slot value entries in map order (empty for a sync snapshot; image
    /// slots after a generator marker are in [`Exit::generators`]).
    pub slots: Vec<SlotValue>,
    /// The snapshot's frame markers, outermost first.
    pub frames: Vec<FrameValue>,
    /// The snapshot's generator markers with their image slots, outermost first (each
    /// generator after the first is consumed by the body of the one before it).
    pub generators: Vec<GenValue>,
    /// Back edges taken before the exit.
    pub iterations: u64,
}

/// The result of a run.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Outcome {
    /// The trace exited.
    Exit(Exit),
    /// The iteration limit was reached.
    Limit {
        /// Back edges taken.
        iterations: u64,
    },
}

/// The IR broke a rule the verifier checks or an unguarded assumption failed.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct InterpError {
    /// The instruction.
    pub at: IrRef,
    /// What went wrong.
    pub message: String,
}

impl fmt::Display for InterpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04}: {}", self.at.ins_number(), self.message)
    }
}

/// What executing one instruction did.
enum Step {
    /// Continue with the next instruction.
    Next,
    /// A guard failed.
    Fail,
    /// `ERRCHK` failed.
    Raise,
}

/// Runs `buf` from its first instruction.
pub fn run(buf: &IrBuf, env: &mut dyn Env, config: &Config) -> Result<Outcome, InterpError> {
    let mut machine = Machine {
        buf,
        env,
        config,
        vals: vec![0; (buf.nins().0 - REF_BIAS) as usize],
    };
    machine.run()
}

/// The interpreter state of one run.
struct Machine<'a> {
    /// The trace.
    buf: &'a IrBuf,
    /// Memory and services.
    env: &'a mut dyn Env,
    /// Frame and thread addresses.
    config: &'a Config,
    /// Register contents per instruction (index `ref - REF_BIAS`).
    vals: Vec<u64>,
}

/// An error at `at`.
fn error(at: IrRef, message: impl Into<String>) -> InterpError {
    InterpError {
        at,
        message: message.into(),
    }
}

/// Keeps the meaningful bits of a raw narrow type.
const fn normalize(t: IrType, bits: u64) -> u64 {
    match t.base().0 {
        17 => bits as i32 as i64 as u64,
        18 => bits & 0xffff_ffff,
        19 => bits & 0xffff,
        20 => bits & 0xff,
        _ => bits,
    }
}

/// Python floor division of 64-bit ints; `None` for a zero divisor or `i64::MIN // -1`.
const fn floor_div(p: i64, q: i64) -> Option<i64> {
    let Some(quotient) = p.checked_div(q) else {
        return None;
    };
    if p % q != 0 && ((p < 0) != (q < 0)) {
        Some(quotient - 1)
    } else {
        Some(quotient)
    }
}

/// Python modulo of 64-bit ints (sign of the divisor); `None` for a zero divisor.
const fn py_mod(p: i64, q: i64) -> Option<i64> {
    if q == 0 {
        return None;
    }
    if q == -1 {
        return Some(0);
    }
    let rem = p % q;
    if rem != 0 && ((rem < 0) != (q < 0)) {
        Some(rem + q)
    } else {
        Some(rem)
    }
}

/// f64 of raw bits.
const fn f(bits: u64) -> f64 {
    f64::from_bits(bits)
}

/// Canonical bits of an f64 result.
const fn fr(value: f64) -> u64 {
    canonical_f64(value.to_bits())
}

impl Machine<'_> {
    /// The register contents of `r`.
    fn val(&self, r: IrRef) -> Result<u64, InterpError> {
        if r.is_const() {
            self.buf
                .const_raw(r)
                .ok_or_else(|| error(r, "not a constant"))
        } else {
            self.vals
                .get((r.0 - REF_BIAS) as usize)
                .copied()
                .ok_or_else(|| error(r, "reference beyond the trace"))
        }
    }

    /// The boxed value of `r`.
    fn boxed(&self, r: IrRef) -> Result<u64, InterpError> {
        box_bits(self.buf.ty(r), self.val(r)?)
            .ok_or_else(|| error(r, "value of a type that does not box"))
    }

    /// How an exit restores the snapshot value `r`: its boxed bits and `false`, or for an
    /// `i64` (a wide Python int) outside the immediate range its raw bits and `true`.
    fn exit_bits(&self, r: IrRef) -> Result<(u64, bool), InterpError> {
        if self.buf.ty(r).base() != IrType::I64 {
            return Ok((self.boxed(r)?, false));
        }
        let value = self.val(r)?;
        match int_raw(value as i64) {
            Some(raw) => box_bits(IrType::INT, raw)
                .map(|bits| (bits, false))
                .ok_or_else(|| error(r, "int that does not box")),
            None => Ok((value, true)),
        }
    }

    /// The main loop.
    fn run(&mut self) -> Result<Outcome, InterpError> {
        let loop_ref = self.buf.inst_refs().find(|r| self.buf.op(*r) == IrOp::LOOP);
        let end = self.buf.nins();
        let mut iterations = 0_u64;
        let mut r = IrRef::BASE;
        loop {
            if r >= end {
                let Some(loop_ref) = loop_ref else {
                    let snapno = self
                        .buf
                        .snapshot_at(end)
                        .ok_or_else(|| error(end, "trace end without a snapshot"))?;
                    return self
                        .exit(ExitKind::End, snapno, end, iterations)
                        .map(Outcome::Exit);
                };
                self.back_edge()?;
                iterations += 1;
                if iterations >= self.config.max_iterations {
                    return Ok(Outcome::Limit { iterations });
                }
                r = IrRef(loop_ref.0 + 1);
                continue;
            }
            let kind = match self.execute(r)? {
                Step::Next => {
                    r = IrRef(r.0 + 1);
                    continue;
                }
                Step::Fail => ExitKind::Guard,
                Step::Raise => ExitKind::Raise,
            };
            let snapno = self
                .buf
                .snapshot_at(r)
                .ok_or_else(|| error(r, "guard without a snapshot"))?;
            return self.exit(kind, snapno, r, iterations).map(Outcome::Exit);
        }
    }

    /// The back edge: every `PHI` takes its second operand's value, all at once.
    fn back_edge(&mut self) -> Result<(), InterpError> {
        let mut updates = Vec::new();
        for r in self.buf.inst_refs() {
            let ins = self.buf.ins(r);
            let sunk = self.buf.sink_tags && ins.r() == crate::ir::RID_SINK;
            if ins.op() == IrOp::PHI && !sunk {
                updates.push((ins.ref1(), self.val(ins.ref2())?));
            }
        }
        for (target, value) in updates {
            self.set(target, value)?;
        }
        Ok(())
    }

    /// Sets the register contents of instruction `r`.
    fn set(&mut self, r: IrRef, value: u64) -> Result<(), InterpError> {
        let slot = self
            .vals
            .get_mut(r.0.wrapping_sub(REF_BIAS) as usize)
            .ok_or_else(|| error(r, "PHI of a constant"))?;
        *slot = value;
        Ok(())
    }

    /// Materialises exit `snapno`.
    fn exit(
        &mut self,
        kind: ExitKind,
        snapno: u32,
        at: IrRef,
        iterations: u64,
    ) -> Result<Exit, InterpError> {
        let snap = self.buf.snaps()[snapno as usize];
        let mut exit = Exit {
            kind,
            snapno,
            at,
            pc: snap.pc,
            sync: snap.is_sync(),
            slots: Vec::new(),
            frames: Vec::new(),
            generators: Vec::new(),
            iterations,
        };
        if exit.sync {
            return Ok(exit);
        }
        let entries: Vec<SnapEntry> = self.buf.snap_entries(snapno).to_vec();
        let mut sunk = Vec::new();
        // Past a function frame marker after the generator markers (a running snapshot, ADR
        // 0117): the entries restore value-stack slots again.
        let mut above = false;
        let mut index = 0;
        while let Some(entry) = entries.get(index) {
            if entry.is_store() {
                self.deferred_store(*entry, snap.ins, &mut sunk)?;
                index += 1;
                continue;
            }
            if entry.is_gen() {
                let data = FrameData(entries.get(index + 1).map_or(0, |word| word.0));
                exit.generators.push(GenValue {
                    object: self.boxed(entry.value())?,
                    resume: data.resume(),
                    image_top: data.nargs(),
                    slots: Vec::new(),
                });
                index += 2;
            } else if entry.is_frame() {
                above |= !exit.generators.is_empty();
                let data = FrameData(entries.get(index + 1).map_or(0, |word| word.0));
                let function = if self.buf.ty(entry.value()).base() == IrType::FUNC {
                    self.boxed(entry.value())?
                } else {
                    let header = entries.get(index + 2)
                        .ok_or_else(|| error(snap.ins, "missing fresh function header slot"))?;
                    self.store_bits(header.value(), snap.ins, &mut sunk)?
                };
                exit.frames.push(FrameValue {
                    base_slot: entry.slot(),
                    function,
                    ret_dst: entry.aux(),
                    resume: data.resume(),
                    flags: data.flags(),
                    nargs: data.nargs(),
                });
                index += 2;
            } else {
                let (bits, big) = if entry.is_sink() {
                    (self.materialise(entry.value(), snap.ins, &mut sunk)?, false)
                } else if entry.is_i32() {
                    let v = i64::from(self.val(entry.value())? as i32);
                    let raw = int_raw(v).ok_or_else(|| error(entry.value(), "i32 that does not box"))?;
                    (
                        box_bits(IrType::INT, raw)
                            .ok_or_else(|| error(entry.value(), "i32 that does not box"))?,
                        false,
                    )
                } else {
                    self.exit_bits(entry.value())?
                };
                let value = SlotValue {
                    slot: entry.slot(),
                    bits,
                    norestore: entry.is_norestore(),
                    big,
                };
                match exit.generators.last_mut() {
                    Some(generator) if !above => generator.slots.push(value),
                    _ => exit.slots.push(value),
                }
                index += 1;
            }
        }
        Ok(exit)
    }

    /// The boxed value of the sunk allocation `alloc` at an exit whose snapshot covers
    /// instructions from `limit`: allocates it once per exit (`done`), replays its sunk stores
    /// in order and runs the write barrier on it (jit-ir.md §5.6).
    fn materialise(
        &mut self,
        alloc: IrRef,
        limit: IrRef,
        done: &mut Vec<(IrRef, u64)>,
    ) -> Result<u64, InterpError> {
        if let Some((_, bits)) = done.iter().find(|(r, _)| *r == alloc) {
            return Ok(*bits);
        }
        let object = crate::ir::sunk::sunk_object(self.buf, alloc, limit)
            .ok_or_else(|| error(alloc, "SINK entry is not a sunk allocation"))?;
        if object.op == IrOp::NEWFUNC {
            let bits = self.make_function(alloc)?;
            done.push((alloc, bits));
            return Ok(bits);
        }
        if object.op == IrOp::NEWDICT {
            let bits = self.dict_recipe(alloc)?;
            done.push((alloc, bits));
            return Ok(bits);
        }
        if object.op == IrOp::NEWMATCH {
            let bits = self.new_match(alloc)?;
            done.push((alloc, bits));
            return Ok(bits);
        }
        if object.op == IrOp::VSTR {
            let args = self.args(self.buf.ins(alloc).ref1())?;
            let bits = self.env.call(crate::helpers::STR_PLAN, &args);
            done.push((alloc, bits));
            return Ok(bits);
        }
        let class = if object.class.0 == 0 || object.op == IrOp::NEWITER {
            0
        } else {
            self.val(object.class)?
        };
        let addr = if object.op == IrOp::NEWMETHOD {
            self.bound_method(alloc, abi::Value::NONE.to_bits())?
        } else if object.op == IrOp::NEWCELL {
            self.empty_cell(class)
        } else if object.op == IrOp::NEWTYPED {
            self.fresh_typed_array(alloc, class, object.count)?
        } else {
            self.env.alloc(object.op, class, object.count)
        };
        if addr == 0 {
            return Err(error(alloc, "failed to materialise sunk allocation"));
        }
        let bits = box_bits(object.ty, addr)
            .ok_or_else(|| error(alloc, "sunk allocation of a type that does not box"))?;
        // Registered before the stores replay, so nested and cyclic references resolve to it.
        done.push((alloc, bits));
        if object.op == IrOp::NEWITER && object.count == crate::ir::ops::NEWITER_RANGE {
            self.fresh_range_iterator(addr);
        } else if object.op == IrOp::NEWITER {
            let sequence = self.store_bits(object.class, limit, done)?;
            self.env.store(
                addr + u64::from(Field::SeqItSequence.offset()),
                Width::W64,
                sequence,
            );
            self.env
                .store(addr + u64::from(Field::SeqItIndex.offset()), Width::W64, 0);
        }
        for store in &object.stores {
            let target = match store.target {
                SunkTarget::DictInline(word) if object.op == IrOp::NEWCOMPACTDICT && word < object.count => {
                    addr + objects::dict::Dict::INLINE_VALUES_OFFSET as u64 + 8 * u64::from(word)
                }
                SunkTarget::DictKey(_) | SunkTarget::DictWord(_) | SunkTarget::DictInline(_) => {
                    return Err(error(alloc, "unexpected dictionary store"));
                }
                SunkTarget::Field(field) => addr + u64::from(field.offset()),
                SunkTarget::Inline(index) => {
                    addr + u64::from(crate::ir::field::inline_value_offset(index))
                }
                SunkTarget::Item(k) => {
                    let items = if object.op == IrOp::NEWLIST {
                        self.env
                            .load(addr + u64::from(Field::ListItems.offset()), Width::W64)
                    } else {
                        addr + u64::from(Field::TupleItem0.offset())
                    };
                    items.wrapping_add((k as u64).wrapping_mul(8))
                }
            };
            let field = match store.target {
                SunkTarget::Field(field) => Some(field.kind()),
                _ => None,
            };
            if crate::ir::sunk::is_sunk(self.buf, store.value) {
                let nested = self.materialise(store.value, limit, done)?;
                self.env.store(target, Width::W64, nested);
            } else {
                self.store_value(target, store.value, field)?;
            }
        }
        self.env.barrier(addr);
        Ok(bits)
    }

    /// The same inline backing recipe as the assembler and native refill.
    fn fresh_typed_array(&mut self, at: IrRef, class: u64, spec: u16) -> Result<u64, InterpError> {
        let layout = vm::js_runtime::buffers::inline_typed_array_layout(spec)
            .ok_or_else(|| error(at, "invalid typed-array allocation recipe"))?;
        let addr = self.env.alloc(IrOp::NEWTYPED, class, spec);
        if addr != 0 {
            for (index, mut bits) in layout.words.into_iter().enumerate() {
                if index == layout.cell || index == layout.data {
                    bits += addr;
                }
                self.env.store(addr + (abi::GcHeader::SIZE + 8 * index) as u64, Width::W64, bits);
            }
        }
        Ok(addr)
    }

    /// The same empty shell for a kept allocation and for an exit before store replay.
    fn empty_cell(&mut self, class: u64) -> u64 {
        let addr = self.env.alloc(IrOp::NEWCELL, class, 0);
        if addr != 0 {
            self.env.store(
                addr + u64::from(Field::CellContents.offset()),
                Width::W64,
                abi::Value::UNBOUND.to_bits(),
            );
        }
        addr
    }

    /// A bound-method shell; a sunk receiver is filled in after its shell is registered.
    fn bound_method(&mut self, r: IrRef, receiver: u64) -> Result<u64, InterpError> {
        let function = self.boxed(self.buf.ins(r).ref1())?;
        let addr = self.env.alloc(IrOp::NEWMETHOD, 0, 0);
        if addr != 0 {
            self.env.store(addr + u64::from(Field::MethodFunc.offset()), Width::W64, function);
            self.env.store(addr + u64::from(Field::MethodSelf.offset()), Width::W64, receiver);
        }
        Ok(addr)
    }

    /// Calls the same constructor for a real allocation and for an exit's private recipe.
    /// A `NEWMATCH`'s array, made by `new_match` from its argument chain: `MISSING` when the
    /// allocation failed.
    fn new_match(&mut self, r: IrRef) -> Result<u64, InterpError> {
        let [payload, subject, last_index] = crate::ir::sunk::match_args(self.buf, self.buf.ins(r).ref1())
            .ok_or_else(|| error(r, "bad NEWMATCH arguments"))?;
        let args = [self.boxed(payload)?, self.boxed(subject)?, self.boxed(last_index)?];
        Ok(self.env.call(crate::helpers::natives::NEW_MATCH, &args))
    }

    fn make_function(&mut self, r: IrRef) -> Result<u64, InterpError> {
        let [code, spec, parent, w0, w1] =
            crate::ir::sunk::format_args(self.buf, self.buf.ins(r).ref1())
                .ok_or_else(|| error(r, "bad NEWFUNC arguments"))?;
        let args = [self.boxed(code)?, self.val(spec)?, self.boxed(parent)?,
            self.boxed(w0)?, self.boxed(w1)?];
        Ok(self.env.call(crate::helpers::MAKE_FUNCTION, &args))
    }

    /// Performs the deferred store `entry` of an exit whose snapshot covers instructions from
    /// `limit` (jit-ir.md §5.10): writes its value into the target of its object as the store
    /// would have (a sunk value materialised once per exit, `done`), then runs the write
    /// barrier.
    fn deferred_store(
        &mut self,
        entry: SnapEntry,
        limit: IrRef,
        done: &mut Vec<(IrRef, u64)>,
    ) -> Result<(), InterpError> {
        let object = self.val(entry.store_object())?;
        let (addr, field) = match entry.store_target() {
            crate::ir::StoreTarget::Field(id) => {
                let field = Field::from_u16(id)
                    .ok_or_else(|| error(entry.store_object(), "deferred store to a bad field"))?;
                (object + u64::from(field.offset()), Some(field.kind()))
            }
            crate::ir::StoreTarget::Inline(index) => (
                object + u64::from(crate::ir::field::inline_value_offset(index)),
                None,
            ),
            // A generator image slot (§11.4): the image follows the object's core inline.
            crate::ir::StoreTarget::Image(slot) => (
                object + u64::from(Field::GenImage.offset()) + 8 * u64::from(slot),
                None,
            ),
            crate::ir::StoreTarget::DictInline(slot) => (
                object + u64::from(Field::DictInlineValues.offset()) + 8 * u64::from(slot),
                None,
            ),
            crate::ir::StoreTarget::DictWord(word) => {
                let entries = self.env.load(
                    object + u64::from(Field::DictEntries.offset()),
                    Width::W64,
                );
                (entries + 8 * u64::from(word), None)
            }
        };
        if entry.is_sink() {
            let bits = self.materialise(entry.value(), limit, done)?;
            self.env.store(addr, Width::W64, bits);
            self.env.barrier(object);
            return Ok(());
        }
        self.store_value(addr, entry.value(), field)?;
        let metadata = matches!(entry.store_target(), crate::ir::StoreTarget::Field(id)
            if Field::from_u16(id).is_some_and(Field::is_item_metadata));
        let boxed = field.is_none() || field == Some(FieldKind::Val);
        if !metadata && (!boxed || abi::Value::from_bits(self.boxed(entry.value())?).is_heap()) {
            self.env.barrier(object);
        }
        Ok(())
    }

    /// The `Value` bits of `r` as a store into an object writes them: a sunk allocation is
    /// materialised (once per exit), anything else boxed by its IR type.
    fn store_bits(
        &mut self,
        r: IrRef,
        limit: IrRef,
        done: &mut Vec<(IrRef, u64)>,
    ) -> Result<u64, InterpError> {
        if crate::ir::sunk::is_sunk(self.buf, r) {
            self.materialise(r, limit, done)
        } else {
            self.boxed(r)
        }
    }

    /// Writes the restorable value entries of the snapshot in effect at `at` into the frame
    /// (`CALLG`).
    fn write_back(&mut self, at: IrRef) -> Result<(), InterpError> {
        let snapno = self
            .buf
            .snapshot_at(at)
            .ok_or_else(|| error(at, "CALLG without a snapshot"))?;
        let limit = self.buf.snaps()[snapno as usize].ins;
        let entries: Vec<SnapEntry> = self.buf.snap_entries(snapno).to_vec();
        let mut sunk = Vec::new();
        for entry in entries {
            if entry.is_frame() {
                return Err(error(at, "CALLG with inlined frames"));
            }
            if !entry.is_norestore() {
                let bits = if entry.is_sink() {
                    self.materialise(entry.value(), limit, &mut sunk)?
                } else {
                    self.boxed(entry.value())?
                };
                let addr = self.config.base + 8 * u64::from(entry.slot());
                self.env.store(addr, Width::W64, bits);
            }
        }
        Ok(())
    }

    /// Converts loaded `Value` bits to type `t`: `Some` raw contents, `None` when a guarded
    /// check failed.
    fn typed(at: IrRef, t: IrType, bits: u64, ints: bool) -> Result<Option<u64>, InterpError> {
        if t.base() == IrType::VAL {
            return Ok(Some(bits));
        }
        match unbox_bits(t, bits, ints) {
            Some(raw) => Ok(Some(raw)),
            None if t.is_guard() => Ok(None),
            None => Err(error(at, "unguarded load of a value of another type")),
        }
    }

    /// Stores `value` at `addr`: boxed into a `Value` word for value types, raw otherwise.
    fn store_value(
        &mut self,
        addr: u64,
        value: IrRef,
        field: Option<FieldKind>,
    ) -> Result<(), InterpError> {
        let t = self.buf.ty(value);
        match field {
            Some(kind) if kind != FieldKind::Val => {
                let bits = self.val(value)?;
                self.env.store(addr, Width::of_bytes(kind.width()), bits);
            }
            _ if t.is_value() => {
                let bits = self.boxed(value)?;
                self.env.store(addr, Width::W64, bits);
            }
            _ => {
                let bits = self.val(value)?;
                self.env.store(addr, Width::of_bytes(t.width()), bits);
            }
        }
        Ok(())
    }

    /// Executes the instruction at `r`; a sunk allocation, store or barrier does nothing.
    fn execute(&mut self, r: IrRef) -> Result<Step, InterpError> {
        let ins = self.buf.ins(r);
        if self.buf.sink_tags && ins.r() == crate::ir::RID_SINK {
            return Ok(Step::Next);
        }
        let op = ins.op();
        let value = match op {
            IrOp::LT
            | IrOp::GE
            | IrOp::LE
            | IrOp::GT
            | IrOp::ULT
            | IrOp::UGE
            | IrOp::ULE
            | IrOp::UGT
            | IrOp::EQ
            | IrOp::NE => {
                let holds = self.compare(op, ins)?;
                return Ok(if holds { Step::Next } else { Step::Fail });
            }
            IrOp::ABC => {
                let (len, index) = (self.val(ins.ref1())?, self.val(ins.ref2())?);
                return Ok(if index < len { Step::Next } else { Step::Fail });
            }
            IrOp::ERRCHK => {
                let bits = self.val(ins.ref1())?;
                return Ok(if bits == abi::Value::ERR.to_bits() {
                    Step::Raise
                } else {
                    Step::Next
                });
            }
            IrOp::POLL => {
                let poll = self.env.load(
                    self.config.th + u64::from(Field::ThPoll.offset()),
                    Width::W32,
                );
                // As the backends: only the trace poll bits make the trace leave.
                let pending = poll & u64::from(abi::Thread::TRACE_POLL_BITS);
                return Ok(if pending == 0 { Step::Next } else { Step::Fail });
            }
            // (`PROF` samples only in machine code: nothing a trace computes depends on it.)
            IrOp::NOP | IrOp::LOOP | IrOp::PHI | IrOp::USE | IrOp::RENAME | IrOp::PROF => 0,
            IrOp::BASE => self.config.base,
            IrOp::TH => self.config.th,
            IrOp::KPRI
            | IrOp::K32
            | IrOp::KINT
            | IrOp::KFLT
            | IrOp::KOBJ
            | IrOp::KPTR
            | IrOp::KVAL
            | IrOp::KI64 => return Err(error(r, "constant in the instruction area")),
            IrOp::SLOAD => {
                let addr = self.config.base + 8 * u64::from(ins.op1);
                let bits = self.env.load(addr, Width::W64);
                match Self::typed(r, ins.t, bits, ins.op2 & SLOAD_INTS != 0)? {
                    Some(raw) => raw,
                    None => return Ok(Step::Fail),
                }
            }
            IrOp::FLOAD | IrOp::ALOAD | IrOp::ILOAD | IrOp::XLOAD => match self.load(r, op, ins)? {
                Some(raw) => raw,
                None => return Ok(Step::Fail),
            },
            IrOp::LPRESENT => {
                return Ok(if self.list_present(ins)? { Step::Next } else { Step::Fail });
            }
            IrOp::DPROBE => match self.dict_probe(r, ins)? {
                Some(index) => index,
                None => return Ok(Step::Fail),
            },
            IrOp::TPROBE => match self.table_probe(r, ins)? {
                Some(index) => index,
                None => return Ok(Step::Fail),
            },
            op if op.is_memory_store() => {
                self.store(op, ins)?;
                0
            }
            op if op.is_atomic() => self.atomic(ins)?,
            IrOp::LREV => {
                let (mut lo, mut hi) = (self.val(ins.ref1())?, self.val(ins.ref2())?);
                while hi.saturating_sub(lo) > 8 {
                    hi -= 8;
                    let first = self.env.load(lo, Width::W64);
                    let last = self.env.load(hi, Width::W64);
                    self.env.store(lo, Width::W64, last);
                    self.env.store(hi, Width::W64, first);
                    lo += 8;
                }
                0
            }
            IrOp::OBAR => {
                let owner = self.val(ins.ref1())?;
                self.env.barrier(owner);
                0
            }
            IrOp::ABAR => {
                let slot = ins.ref2();
                let (index, heap) = if self.buf.op(slot) == IrOp::CARG {
                    let pair = self.buf.ins(slot);
                    (
                        pair.ref1(),
                        abi::Value::from_bits(self.val(pair.ref2())?).is_heap(),
                    )
                } else {
                    (slot, true)
                };
                if heap {
                    let owner = self.val(ins.ref1())?;
                    let index = self.val(index)?;
                    self.env.item_barrier(owner, index);
                }
                0
            }
            IrOp::NEWTUPLE
            | IrOp::NEWLIST
            | IrOp::NEWOBJ
            | IrOp::NEWSTR
            | IrOp::NEWSTRJOIN
            | IrOp::NEWCOMPACTDICT
            | IrOp::NEWBIGINT => {
                let (type_addr, count) = if matches!(
                    op,
                    IrOp::NEWOBJ | IrOp::NEWSTR | IrOp::NEWSTRJOIN | IrOp::NEWCOMPACTDICT | IrOp::NEWBIGINT
                ) {
                    (self.val(ins.ref1())?, ins.op2)
                } else {
                    (0, ins.op1)
                };
                match self.env.alloc(op, type_addr, count) {
                    0 => return Ok(Step::Fail),
                    addr => addr,
                }
            }
            IrOp::NEWTYPED => {
                let class = self.val(ins.ref1())?;
                match self.fresh_typed_array(r, class, ins.op2)? {
                    0 => return Ok(Step::Fail),
                    addr => addr,
                }
            }
            IrOp::NEWCELL => {
                let class = self.val(ins.ref1())?;
                match self.empty_cell(class) {
                    0 => return Ok(Step::Fail),
                    addr => addr,
                }
            }
            IrOp::NEWITER if ins.op2 == crate::ir::ops::NEWITER_RANGE => {
                match self.env.alloc(op, 0, ins.op2) {
                    0 => return Ok(Step::Fail),
                    addr => {
                        self.fresh_range_iterator(addr);
                        addr
                    }
                }
            }
            IrOp::NEWITER => {
                let sequence = self.boxed(ins.ref1())?;
                match self.env.alloc(op, 0, ins.op2) {
                    0 => return Ok(Step::Fail),
                    addr => {
                        let at = |field: Field| addr + u64::from(field.offset());
                        self.env
                            .store(at(Field::SeqItSequence), Width::W64, sequence);
                        self.env.store(at(Field::SeqItIndex), Width::W64, 0);
                        addr
                    }
                }
            }
            IrOp::NEWMETHOD => {
                let receiver = self.boxed(ins.ref2())?;
                match self.bound_method(r, receiver)? {
                    0 => return Ok(Step::Fail),
                    addr => addr,
                }
            }
            IrOp::NEWDICT => {
                let bits = self.dict_recipe(r)?;
                if bits == abi::Value::MISSING.to_bits() {
                    return Ok(Step::Fail);
                }
                unbox_bits(IrType::DICT, bits, false)
                    .ok_or_else(|| error(r, "dictionary recipe did not make a dict"))?
            }
            IrOp::NEWMATCH => match self.new_match(r)? {
                bits if bits == abi::Value::MISSING.to_bits() => return Ok(Step::Fail),
                bits => unbox_bits(IrType::LIST, bits, false)
                    .ok_or_else(|| error(r, "new_match returned no list"))?,
            },
            IrOp::NEWFUNC => {
                match self.make_function(r)? {
                    bits if bits == abi::Value::ERR.to_bits() => return Ok(Step::Fail),
                    bits => unbox_bits(IrType::FUNC, bits, false)
                        .ok_or_else(|| error(r, "make_function returned no function"))?,
                }
            }
            op if let Some(predicate) = op.predicate() => u64::from(self.compare(predicate, ins)?),
            IrOp::CARG => 0,
            IrOp::SELECT => {
                let pair = self.buf.ins(ins.ref2());
                self.val(if self.val(ins.ref1())? != 0 { pair.ref1() } else { pair.ref2() })?
            }
            IrOp::FSQRT2 | IrOp::FDIV2 => self.paired(r, ins, false)?,
            IrOp::FHI => self.paired(ins.ref1(), self.buf.ins(ins.ref1()), true)?,
            op if op.is_call() => {
                let args = self.args(ins.ref1())?;
                normalize(ins.t, self.env.call(crate::ir::CallId(ins.op2), &args))
            }
            IrOp::CALLG => {
                self.write_back(r)?;
                let pc = self.val(ins.ref1())? as u32;
                self.env.step(pc);
                0
            }
            _ => match self.arith(r, op, ins)? {
                Some(raw) => raw,
                None => return Ok(Step::Fail),
            },
        };
        self.set(r, value)?;
        Ok(Step::Next)
    }

    /// Run a dictionary recipe against the environment's ordinary dict helpers.
    fn dict_recipe(&mut self, r: IrRef) -> Result<u64, InterpError> {
        let pairs = crate::ir::sunk::dict_fields(self.buf, self.buf.ins(r))
            .ok_or_else(|| error(r, "invalid dictionary recipe"))?;
        let mapping = self.env.call(crate::helpers::NEW_DICT, &[]);
        if mapping == abi::Value::ERR.to_bits() {
            return Ok(abi::Value::MISSING.to_bits());
        }
        for (key, value) in pairs {
            let args = [mapping, self.boxed(key)?, self.boxed(value)?];
            if self.env.call(crate::helpers::DICT_SET, &args) != abi::Value::NONE.to_bits() {
                return Ok(abi::Value::MISSING.to_bits());
            }
        }
        Ok(mapping)
    }

    /// One result of the paired operation `ins` at `r` (`FSQRT2`, `FDIV2`): its first, or
    /// with `high` its second (the one `FHI` reads).
    fn paired(&self, r: IrRef, ins: IrIns, high: bool) -> Result<u64, InterpError> {
        let lane = |pair: IrRef| {
            let pair = self.buf.ins(pair);
            self.val(if high { pair.ref2() } else { pair.ref1() })
                .map(f64::from_bits)
        };
        match ins.op() {
            IrOp::FSQRT2 => {
                let x = self.val(if high { ins.ref2() } else { ins.ref1() })?;
                Ok(fr(f64::from_bits(x).sqrt()))
            }
            IrOp::FDIV2 => Ok(fr(lane(ins.ref1())? / lane(ins.ref2())?)),
            _ => Err(error(r, "FHI of no paired operation")),
        }
    }

    /// Writes the fields of a fresh range iterator (`NEWITER` of kind `NEWITER_RANGE`) at
    /// `addr`: current 0, step 1, nothing remaining, as `objects::range::exhausted_iter`.
    fn fresh_range_iterator(&mut self, addr: u64) {
        let int = |value: i64| abi::Value::int(value).map_or(0, abi::Value::to_bits);
        for (field, value) in [
            (Field::RangeItCurrent, 0),
            (Field::RangeItStep, 1),
            (Field::RangeItRemaining, 0),
        ] {
            self.env
                .store(addr + u64::from(field.offset()), Width::W64, int(value));
        }
    }

    /// The IR arguments of a call whose op1 is `first` (0, a single ref or a `CARG` chain).
    fn args(&self, first: IrRef) -> Result<Vec<u64>, InterpError> {
        let mut args = Vec::new();
        if first.0 == 0 {
            return Ok(args);
        }
        let mut cursor = first;
        while !cursor.is_const() && self.buf.op(cursor) == IrOp::CARG {
            let cell = self.buf.ins(cursor);
            args.push(self.val(cell.ref2())?);
            cursor = cell.ref1();
        }
        args.push(self.val(cursor)?);
        args.reverse();
        Ok(args)
    }

    /// The ten compares.
    fn compare(&self, op: IrOp, ins: IrIns) -> Result<bool, InterpError> {
        let t = self.buf.ty(ins.ref1()).base();
        let (a, b) = (self.val(ins.ref1())?, self.val(ins.ref2())?);
        if t == IrType::FLT {
            use core::cmp::Ordering::{Equal, Greater, Less};
            let order = f(a).partial_cmp(&f(b));
            return Ok(match op {
                IrOp::LT => order == Some(Less),
                IrOp::GE => matches!(order, Some(Greater | Equal)),
                IrOp::LE => matches!(order, Some(Less | Equal)),
                IrOp::GT => order == Some(Greater),
                IrOp::ULT => matches!(order, None | Some(Less)),
                IrOp::UGE => matches!(order, None | Some(Greater | Equal)),
                IrOp::ULE => matches!(order, None | Some(Less | Equal)),
                IrOp::UGT => matches!(order, None | Some(Greater)),
                IrOp::EQ => order == Some(Equal),
                _ => order != Some(Equal),
            });
        }
        let unsigned_order = t == IrType::PTR;
        let (sa, sb) = (a as i64, b as i64);
        Ok(match op {
            IrOp::LT if !unsigned_order => sa < sb,
            IrOp::GE if !unsigned_order => sa >= sb,
            IrOp::LE if !unsigned_order => sa <= sb,
            IrOp::GT if !unsigned_order => sa > sb,
            IrOp::LT | IrOp::ULT => a < b,
            IrOp::GE | IrOp::UGE => a >= b,
            IrOp::LE | IrOp::ULE => a <= b,
            IrOp::GT | IrOp::UGT => a > b,
            IrOp::EQ => a == b,
            _ => a != b,
        })
    }

    /// Test an already bounded list index without consulting prototypes or guest code.
    fn list_present(&mut self, ins: IrIns) -> Result<bool, InterpError> {
        use objects::list;
        let owner = self.val(ins.ref1())?;
        let index = self.val(ins.ref2())?;
        let aux = self.env.load(owner + u64::from(Field::HdrAux.offset()), Width::W32);
        if aux & u64::from(list::JS_LOCKED) != 0 {
            return Ok(false);
        }
        if aux & u64::from(list::JS_HOLES) == 0 {
            return Ok(true);
        }
        let capacity = self.env.load(owner + u64::from(Field::ListCap.offset()), Width::W64);
        let items = self.env.load(owner + u64::from(Field::ListItems.offset()), Width::W64);
        let word = items + 8 * (capacity + list::BITMAP_PAST_CAP as u64 + index / 64);
        Ok(self.env.load(word, Width::W64) & (1 << (index % 64)) == 0)
    }

    /// Probes for the exact key by identity, exiting when Python equality might be needed.
    fn dict_probe(&mut self, r: IrRef, ins: IrIns) -> Result<Option<u64>, InterpError> {
        let args = crate::ir::ops::DictProbeArgs::decode(self.buf, ins.ref2())
            .ok_or_else(|| error(r, "bad DPROBE arguments"))?;
        let entries = self.val(ins.ref1())?;
        let indices = self.val(args.indices)?;
        let key = self.val(args.key)?;
        let hash = self.val(args.hash)?;
        let mask = self.val(args.mask)?;
        let layout = args.layout;
        let stride = if layout.general { 24 } else { 16 };
        let width = Width::of_bytes(layout.width());
        let dummy = u64::from(layout.dummy());
        let mut slot = hash & mask;
        let mut perturb = hash;
        loop {
            let index = self
                .env
                .load(indices + slot * u64::from(layout.width()), width);
            if index > dummy {
                return Ok((layout.kind == DictProbeKind::Absent).then_some(index));
            }
            if index < dummy {
                let at = entries + stride * index;
                let stored = self.env.load(at + (stride - 16), Width::W64);
                if stored == key {
                    return Ok(match layout.kind {
                        DictProbeKind::Entry => Some(index),
                        DictProbeKind::Bucket => Some(slot),
                        DictProbeKind::Absent => None,
                    });
                }
                let hash_at = if layout.general {
                    at
                } else {
                    (stored & abi::Value::PAYLOAD_MASK) + u64::from(Field::StrHash.offset())
                };
                if self.env.load(hash_at, Width::W64) == hash {
                    return Ok(None);
                }
            }
            perturb >>= 5;
            slot = (slot.wrapping_mul(5).wrapping_add(perturb).wrapping_add(1)) & mask;
        }
    }

    fn table_probe(&mut self, r: IrRef, ins: IrIns) -> Result<Option<u64>, InterpError> {
        let args = crate::ir::ops::TableProbeArgs::decode(self.buf, ins.ref2())
            .ok_or_else(|| error(r, "bad TPROBE arguments"))?;
        let entries = self.val(ins.ref1())?;
        let slots = self.val(args.slots)?;
        let key = self.val(args.key)?;
        let hash = self.val(args.hash)?;
        let mask = self.val(args.mask)?;
        let mut slot = hash & mask;
        loop {
            let pos = self.env.load(slots + slot * 4, Width::W32);
            if pos == u64::from(u32::MAX) {
                return Ok(Some(if args.layout.bucket { !slot } else { u64::MAX }));
            }
            let entry = entries + (pos << args.layout.stride_log);
            let hit = Some(if args.layout.bucket { slot } else { pos });
            let same_hash = args.layout.matching == TableProbeMatch::Identity
                || self.env.load(entry + u64::from(args.layout.hash_offset), Width::W64) == hash;
            if same_hash {
                if args.layout.matching == TableProbeMatch::Hash
                    || self.env.load(entry + u64::from(args.layout.key_offset), Width::W64) == key
                {
                    return Ok(hit);
                }
                if args.layout.matching == TableProbeMatch::Exact {
                    return Ok(None);
                }
            }
            slot = slot.wrapping_add(1) & mask;
        }
    }

    /// Loads through `FLOAD`, `ALOAD`, `ILOAD`, `XLOAD`; `None` when a guarded check failed.
    fn load(&mut self, r: IrRef, op: IrOp, ins: IrIns) -> Result<Option<u64>, InterpError> {
        let base = self.val(ins.ref1())?;
        match op {
            IrOp::FLOAD => {
                let field = Field::from_u16(ins.op2).ok_or_else(|| error(r, "bad field"))?;
                let addr = base + u64::from(field.offset());
                let kind = field.kind();
                let bits = self.env.load(addr, Width::of_bytes(kind.width()));
                if kind == FieldKind::Val {
                    Self::typed(r, ins.t, bits, false)
                } else {
                    Ok(Some(normalize(ins.t, bits)))
                }
            }
            IrOp::ALOAD | IrOp::ILOAD => {
                let bits = self.env.load(base, Width::W64);
                Self::typed(r, ins.t, bits, false)
            }
            IrOp::XLOAD if ins.op2 & crate::ir::ops::XLOAD_ATOMIC != 0 => Ok(Some(self.env.load_atomic(base))),
            _ => {
                let width = Width::of_bytes(1 << (ins.op2 & XLOAD_WIDTH));
                let bits = self.env.load(base, width);
                if ins.op2 & XLOAD_VALUE != 0 {
                    Self::typed(r, ins.t, bits, false)
                } else if ins.t.base() == IrType::FLT {
                    Ok(Some(canonical_f64(bits)))
                } else {
                    Ok(Some(normalize(ins.t, bits)))
                }
            }
        }
    }

    /// One atomic step in the reference interpreter's single-agent memory model.
    fn atomic(&mut self, ins: IrIns) -> Result<u64, InterpError> {
        let op = ins.op();
        let addr = self.val(ins.ref1())?;
        let width = Width::of_bytes(if op == IrOp::ATSTORE {
            self.buf.ty(ins.ref2()).width()
        } else {
            ins.t.width()
        });
        if op == IrOp::ATSTORE {
            let value = self.val(ins.ref2())?;
            self.env.store(addr, width, value);
            return Ok(0);
        }
        let old = normalize(ins.t, self.env.load(addr, width));
        if op == IrOp::ATLOAD {
            return Ok(old);
        }
        let new = if op == IrOp::ATCAS {
            let pair = self.buf.ins(ins.ref2());
            if old != self.val(pair.ref1())? {
                return Ok(old);
            }
            self.val(pair.ref2())?
        } else {
            let rhs = self.val(ins.ref2())?;
            match op {
                IrOp::ATADD => old.wrapping_add(rhs),
                IrOp::ATSUB => old.wrapping_sub(rhs),
                IrOp::ATAND => old & rhs,
                IrOp::ATOR => old | rhs,
                IrOp::ATXOR => old ^ rhs,
                IrOp::ATXCHG => rhs,
                _ => unreachable!("atomic RMW"),
            }
        };
        self.env.store(addr, width, new);
        Ok(old)
    }

    /// Stores through a field, item, raw or relaxed atomic address.
    fn store(&mut self, op: IrOp, ins: IrIns) -> Result<(), InterpError> {
        let addr = self.val(ins.ref1())?;
        if op == IrOp::XASTORE {
            let bits = self.val(ins.ref2())?;
            self.env.store_atomic(addr, bits);
            return Ok(());
        }
        let field = if op == IrOp::FSTORE {
            let fref = self.buf.ins(ins.ref1());
            Some(
                Field::from_u16(fref.op2)
                    .ok_or_else(|| error(ins.ref1(), "bad field"))?
                    .kind(),
            )
        } else {
            None
        };
        self.store_value(addr, ins.ref2(), field)
    }

    /// Arithmetic, conversions and address computations; `None` when a guard failed.
    fn arith(&self, r: IrRef, op: IrOp, ins: IrIns) -> Result<Option<u64>, InterpError> {
        let t = ins.t.base();
        let a = self.val(ins.ref1())?;
        let b = if op.info().op2 == crate::ir::Operand::Ref {
            self.val(ins.ref2())?
        } else {
            u64::from(ins.op2)
        };
        let int = t == IrType::INT;
        let flt = t == IrType::FLT;
        // `i64` overflow-checked arithmetic: a wide Python int (jit-ir.md §2.1).
        let i64t = t == IrType::I64;
        let wide = |value: Option<i64>| value.map(|v| v as u64);
        Ok(match op {
            // Binary32 arithmetic on the raw bits (the result's NaN payload is never
            // observed: only `CONV f32.flt` reads it, and that canonicalizes).
            IrOp::ADD | IrOp::SUB | IrOp::MUL | IrOp::DIV | IrOp::FPMATH if t == IrType::F32 => {
                let (x, y) = (f32::from_bits(a as u32), f32::from_bits(b as u32));
                let z = match op {
                    IrOp::ADD => x + y,
                    IrOp::SUB => x - y,
                    IrOp::MUL => x * y,
                    IrOp::DIV => x / y,
                    _ if ins.op2 == FPM_SQRT => x.sqrt(),
                    _ => return Err(error(r, "bad f32 FPMATH function")),
                };
                Some(u64::from(z.to_bits()))
            }
            IrOp::ADD if flt => Some(fr(f(a) + f(b))),
            IrOp::SUB if flt => Some(fr(f(a) - f(b))),
            IrOp::MUL if flt => Some(fr(f(a) * f(b))),
            IrOp::DIV => Some(fr(f(a) / f(b))),
            IrOp::MULERR => Some(fr(f(a).mul_add(f(b), -(f(a) * f(b))))),
            IrOp::ADD => Some(normalize(t, a.wrapping_add(b))),
            IrOp::SUB => Some(normalize(t, a.wrapping_sub(b))),
            IrOp::MUL if int => Some(a.wrapping_mul(int_payload(b) as u64)),
            IrOp::MUL => Some(normalize(t, a.wrapping_mul(b))),
            IrOp::UMULH => Some(crate::ir::types::umulh(a, b)),
            IrOp::NEG if flt => Some(fr(-f(a))),
            IrOp::NEG if int => wide((a as i64).checked_neg()),
            IrOp::NEG => Some(normalize(t, a.wrapping_neg())),
            IrOp::ABS if flt => Some(fr(f(a).abs())),
            IrOp::ABS if int => wide((a as i64).checked_abs()),
            IrOp::ABS => Some((a as i64).wrapping_abs() as u64),
            IrOp::MIN if flt => Some(if f(b) < f(a) { b } else { a }),
            IrOp::MAX if flt => Some(if f(b) > f(a) { b } else { a }),
            IrOp::MIN => Some(if (b as i64) < (a as i64) { b } else { a }),
            IrOp::MAX => Some(if (b as i64) > (a as i64) { b } else { a }),
            IrOp::F32PACK => Some(u64::from((f(a) as f32).to_bits())),
            IrOp::F32UNPACK => Some(fr(f64::from(f32::from_bits(a as u32)))),
            IrOp::BSWAP => Some(crate::ir::types::byte_swap(t, a)),
            IrOp::FTOI32 => Some(u64::from(vm::js_runtime::js_to_int32_f64(f(a)) as u32)),
            IrOp::FPMATH => {
                let x = f(a);
                let y = match ins.op2 {
                    FPM_FLOOR => x.floor(),
                    FPM_CEIL => x.ceil(),
                    FPM_TRUNC => x.trunc(),
                    FPM_SQRT => x.sqrt(),
                    FPM_F32 => f64::from(x as f32),
                    _ => return Err(error(r, "bad FPMATH function")),
                };
                Some(fr(y))
            }
            // On `int` the shifted representation overflows exactly when the payload leaves
            // the immediate range; on `i64` the value leaves the 64-bit range.
            IrOp::ADDOV => wide((a as i64).checked_add(b as i64)),
            IrOp::SUBOV => wide((a as i64).checked_sub(b as i64)),
            IrOp::MULOV if i64t => wide((a as i64).checked_mul(b as i64)),
            IrOp::MULOV => wide((a as i64).checked_mul(int_payload(b))),
            IrOp::FLOORDIV if i64t => wide(floor_div(a as i64, b as i64)),
            IrOp::FLOORDIV => floor_div(int_payload(a), int_payload(b)).and_then(int_raw),
            IrOp::MOD if i64t => wide(py_mod(a as i64, b as i64)),
            IrOp::MOD => py_mod(int_payload(a), int_payload(b)).and_then(int_raw),
            IrOp::BAND => Some(normalize(t, a & b)),
            IrOp::BOR => Some(normalize(t, a | b)),
            IrOp::BXOR => Some(normalize(t, a ^ b)),
            IrOp::BNOT if int => Some(a ^ !crate::ir::types::INT_LOW_MASK),
            IrOp::BNOT => Some(normalize(t, !a)),
            IrOp::CLZ if b == 32 => Some(u64::from((a as u32).leading_zeros())),
            IrOp::CLZ => Some(u64::from(a.leading_zeros())),
            IrOp::CTZ if b == 32 => Some(u64::from((a as u32).trailing_zeros())),
            IrOp::CTZ => Some(u64::from(a.trailing_zeros())),
            IrOp::POPCNT => Some(u64::from(a.count_ones())),
            IrOp::BSHL => Some(normalize(t, a << (b & 63))),
            IrOp::BSHR => Some(normalize(t, a >> (b & 63))),
            IrOp::BSAR => Some(normalize(t, ((a as i64) >> (b & 63)) as u64)),
            IrOp::PSHL if i64t => wide(py_shl_wide(a as i64, b as i64)),
            IrOp::PSHL => py_shl(int_payload(a), b as i64),
            IrOp::PSAR if i64t => wide(py_sar(a as i64, b as i64)),
            IrOp::PSAR => py_sar(int_payload(a), b as i64).and_then(int_raw),
            IrOp::CONV => match Self::conv(r, ins.op2, a)? {
                Some(raw) => Some(raw),
                None if ins.t.is_guard() => None,
                None => return Err(error(r, "unguarded CONV out of range")),
            },
            IrOp::BOX => Some(self.boxed(ins.ref1())?),
            IrOp::UNBOX => match unbox_bits(t, a, ins.op2 == UNBOX_INTS) {
                Some(raw) => Some(raw),
                None if ins.t.is_guard() => None,
                None => return Err(error(r, "unguarded UNBOX of a value of another type")),
            },
            IrOp::FREF => {
                let field = Field::from_u16(ins.op2).ok_or_else(|| error(r, "bad field"))?;
                Some(a + u64::from(field.offset()))
            }
            IrOp::AREF => Some(a.wrapping_add(b.wrapping_mul(8))),
            IrOp::IREF => Some(a + u64::from(crate::ir::field::inline_value_offset(ins.op2))),
            _ => return Err(error(r, format!("{} is not executable here", op.name()))),
        })
    }

    /// `CONV` by mode; `None` when a checked conversion fails.
    fn conv(r: IrRef, mode: u16, a: u64) -> Result<Option<u64>, InterpError> {
        let (src, dst) = (conv_src(mode).0, conv_dst(mode).0);
        Ok(match (src, dst) {
            (5, 6) => Some(fr(int_payload(a) as f64)),
            (4, 5) => int_raw(i64::from(a & 1 == 1)),
            (6, 5) => {
                let x = f(a);
                if x.is_finite() && x.fract() == 0.0 && x.abs() < 9.3e18 {
                    int_raw(x as i64)
                } else {
                    None
                }
            }
            (5, 16) => Some(int_payload(a) as u64),
            (16..=20, 5) => int_raw(a as i64),
            (16, 6) => Some(fr(a as i64 as f64)),
            (14 | 17..=20, 16) => Some(a), // `val.i64` reinterprets the boxed bits.
            (16, 17) => Some(a as i32 as i64 as u64),
            (16, 18) => Some(a & 0xffff_ffff),
            (16, 19) => Some(a & 0xffff),
            (16, 20) => Some(a & 0xff),
            (6, 21) => Some(u64::from((f(a) as f32).to_bits())),
            (21, 6) => Some(fr(f64::from(f32::from_bits(a as u32)))),
            _ => return Err(error(r, format!("bad CONV mode {mode:#x}"))),
        })
    }
}

/// Python `p << count`; `None` for a negative count or a result outside the signed 64-bit
/// range.
fn py_shl_wide(p: i64, count: i64) -> Option<i64> {
    if count < 0 {
        return None;
    }
    if p == 0 {
        return Some(0);
    }
    if count >= 64 {
        return None;
    }
    i64::try_from(i128::from(p) << count).ok()
}

/// Python `p << count` on payloads; `None` for a negative count or a result outside the
/// immediate range.
fn py_shl(p: i64, count: i64) -> Option<u64> {
    int_raw(py_shl_wide(p, count)?)
}

/// Python `p >> count`; `None` for a negative count.
const fn py_sar(p: i64, count: i64) -> Option<i64> {
    if count < 0 {
        None
    } else {
        Some(p >> if count < 63 { count } else { 63 })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use abi::Value;

    use super::*;
    use crate::ir::parse::parse;
    use crate::ir::verify::verify;

    /// Memory as a word map, a bump allocator, recorded calls and steps.
    #[derive(Default)]
    struct FakeEnv {
        words: HashMap<u64, u64>,
        next: u64,
        calls: Vec<(u16, Vec<u64>)>,
        call_result: u64,
        steps: Vec<u32>,
        barriers: Vec<u64>,
        out_of_memory: bool,
    }

    impl Env for FakeEnv {
        fn load(&mut self, addr: u64, width: Width) -> u64 {
            let word = self.words.get(&(addr & !7)).copied().unwrap_or(0);
            let shift = (addr & 7) * 8;
            let bits = width.bytes() * 8;
            let mask = if bits == 64 {
                u64::MAX
            } else {
                (1 << bits) - 1
            };
            (word >> shift) & mask
        }

        fn store(&mut self, addr: u64, width: Width, bits: u64) {
            let key = addr & !7;
            let shift = (addr & 7) * 8;
            let size = width.bytes() * 8;
            let mask = if size == 64 {
                u64::MAX
            } else {
                ((1_u64 << size) - 1) << shift
            };
            let word = self.words.get(&key).copied().unwrap_or(0);
            self.words
                .insert(key, (word & !mask) | ((bits << shift) & mask));
        }

        fn alloc(&mut self, _op: IrOp, _type_addr: u64, count: u16) -> u64 {
            if self.out_of_memory {
                return 0;
            }
            self.next += 0x100 + 8 * u64::from(count);
            0x10_0000 + self.next
        }

        fn call(&mut self, id: CallId, args: &[u64]) -> u64 {
            self.calls.push((id.0, args.to_vec()));
            self.call_result
        }

        fn step(&mut self, pc: u32) {
            self.steps.push(pc);
        }

        fn barrier(&mut self, owner: u64) {
            self.barriers.push(owner);
        }
    }

    const BASE: u64 = 0x1000;
    const TH: u64 = 0x8000;

    fn config(max_iterations: u64) -> Config {
        Config {
            base: BASE,
            th: TH,
            max_iterations,
        }
    }

    fn int(v: i64) -> u64 {
        Value::int(v).expect("immediate").to_bits()
    }

    fn frame(env: &mut FakeEnv, slots: &[u64]) {
        for (index, bits) in slots.iter().enumerate() {
            env.store(BASE + 8 * index as u64, Width::W64, *bits);
        }
    }

    /// `bench/count_loop.py`'s inner loop `while i < n: s += 1; i += 1` with `n` in r0, `s` in
    /// r1, `i` in r2, after loop optimisation (pre-roll, LOOP, body, PHIs).
    const COUNT_LOOP: &str = "trace 1 start 4
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 int KINT 1
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #1 #0x1
0003 > + int ADDOV 0002 K004
snap 1 ins 0004 pc 5 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0003 ]
0004 > int SLOAD #2 #0x1
0005 > + int ADDOV 0004 K004
snap 2 ins 0006 pc 6 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0003 2:0005 ]
0006 > int SLOAD #0 #0x1
0007 > nil LT 0005 0006
snap 3 ins 0008 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0003 2:0005 ]
0008 > nil LOOP
0009 > int ADDOV 0003 K004
snap 4 ins 0010 pc 5 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0009 2:0005 ]
0010 > int ADDOV 0005 K004
snap 5 ins 0011 pc 6 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0009 2:0010 ]
0011 > nil LT 0010 0006
0012 int PHI 0003 0009
0013 int PHI 0005 0010
";

    fn count_loop() -> IrBuf {
        let buf = parse(COUNT_LOOP).expect("parses");
        verify(&buf, None).expect("verifies");
        buf
    }

    fn exit_of(outcome: Outcome) -> Exit {
        match outcome {
            Outcome::Exit(exit) => exit,
            Outcome::Limit { iterations } => panic!("limit after {iterations}"),
        }
    }

    fn slot(exit: &Exit, n: u32) -> u64 {
        exit.slots
            .iter()
            .find(|value| value.slot == n)
            .map(|value| value.bits)
            .expect("slot in the snapshot")
    }

    /// An exit through a running snapshot (ADR 0117): two generator markers with their image
    /// entries, then a function frame above the inner body whose entries are stack slots.
    #[test]
    fn a_running_exit_reports_images_and_stack_slots_apart() {
        let text = "trace 1 start 4
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 int KINT 1
k K006 func KOBJ 0x1000
k K008 obj KOBJ 0x2000
k K010 obj KOBJ 0x3000
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #0 #0x1
0003 > + int ADDOV 0002 K004
snap 1 ins 0004 pc 7 top 40 depth 3 flags 4 count 0 mcofs 0 [ 1:0003 G:K008/9/20/3/0 5:0003 \
G:K010/12/6/4/2 1:0002 F30:K006/0/9/0/1 31:0003 ]
0004 > nil LT 0003 K004
";
        let buf = parse(text).expect("parses");
        verify(&buf, None).expect("verifies");
        let mut env = FakeEnv::default();
        frame(&mut env, &[int(1)]);
        let exit = exit_of(run(&buf, &mut env, &config(1)).expect("runs"));
        assert_eq!(exit.snapno, 1);
        assert_eq!(exit.pc, 7);
        assert_eq!(exit.generators.len(), 2);
        let images: Vec<Vec<(u32, u64)>> = exit
            .generators
            .iter()
            .map(|generator| {
                generator
                    .slots
                    .iter()
                    .map(|value| (value.slot, value.bits))
                    .collect()
            })
            .collect();
        assert_eq!(images, [vec![(5, int(2))], vec![(1, int(1))]]);
        assert_eq!(
            exit.generators
                .iter()
                .map(|generator| generator.resume)
                .collect::<Vec<_>>(),
            [9, 12]
        );
        assert_eq!(exit.frames.len(), 1);
        assert_eq!(exit.frames[0].base_slot, 30);
        assert_eq!(slot(&exit, 1), int(2));
        assert_eq!(slot(&exit, 31), int(2));
        assert_eq!(exit.slots.len(), 2);
    }

    /// A raise exit inside the innermost of two inlined generator bodies (ADR 0117): a running
    /// snapshot of generator markers alone, every entry after them an image slot.
    #[test]
    fn a_running_raise_exit_has_only_generator_frames() {
        let text = "trace 1 start 4
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 int KINT 1
k K006 obj KOBJ 0x2000
k K008 obj KOBJ 0x3000
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #0 #0x1
0003 > + int ADDOV 0002 K004
snap 1 ins 0004 pc 7 top 40 depth 2 flags 4 count 0 mcofs 0 [ 1:0003 G:K006/9/20/3/0 5:0003 \
G:K008/12/6/4/2 1:0002 3:0003 ]
0004 > nil LT 0003 K004
";
        let buf = parse(text).expect("parses");
        verify(&buf, None).expect("verifies");
        let mut env = FakeEnv::default();
        frame(&mut env, &[int(1)]);
        let exit = exit_of(run(&buf, &mut env, &config(1)).expect("runs"));
        assert_eq!(exit.snapno, 1);
        assert_eq!(exit.pc, 7);
        assert!(exit.frames.is_empty());
        let images: Vec<Vec<(u32, u64)>> = exit
            .generators
            .iter()
            .map(|generator| {
                generator
                    .slots
                    .iter()
                    .map(|value| (value.slot, value.bits))
                    .collect()
            })
            .collect();
        assert_eq!(images, [vec![(5, int(2))], vec![(1, int(1)), (3, int(2))]]);
        assert_eq!(slot(&exit, 1), int(2));
        assert_eq!(exit.slots.len(), 1);
    }

    #[test]
    fn count_loop_runs_to_the_loop_exit() {
        let buf = count_loop();
        let mut env = FakeEnv::default();
        frame(&mut env, &[int(10), int(0), int(0)]);
        let exit = exit_of(run(&buf, &mut env, &config(1000)).expect("runs"));
        assert_eq!(exit.kind, ExitKind::Guard);
        assert_eq!(exit.snapno, 5);
        assert_eq!(exit.pc, 6);
        assert_eq!(exit.at, IrRef(REF_BIAS + 11));
        assert_eq!(slot(&exit, 1), int(10));
        assert_eq!(slot(&exit, 2), int(10));
        assert_eq!(exit.iterations, 8);
    }

    #[test]
    fn count_loop_exits_before_overflow() {
        let buf = count_loop();
        let mut env = FakeEnv::default();
        frame(&mut env, &[int(1000), int(Value::INT_MAX - 2), int(0)]);
        let exit = exit_of(run(&buf, &mut env, &config(1000)).expect("runs"));
        // Pre-roll: s = MAX-1; body 1: s = MAX; body 2: the add overflows.
        assert_eq!(exit.kind, ExitKind::Guard);
        assert_eq!(exit.at, IrRef(REF_BIAS + 9));
        assert_eq!(exit.snapno, 3);
        assert_eq!(exit.pc, 4);
        assert_eq!(slot(&exit, 1), int(Value::INT_MAX));
        assert_eq!(slot(&exit, 2), int(2));
        assert_eq!(exit.iterations, 1);
    }

    #[test]
    fn count_loop_type_guard_fails_on_a_float_bound() {
        let buf = count_loop();
        let mut env = FakeEnv::default();
        frame(&mut env, &[Value::from_f64(10.0).to_bits(), int(0), int(0)]);
        let exit = exit_of(run(&buf, &mut env, &config(1000)).expect("runs"));
        assert_eq!(exit.at, IrRef(REF_BIAS + 6));
        assert_eq!(exit.snapno, 2);
        assert_eq!(slot(&exit, 1), int(1));
        assert_eq!(slot(&exit, 2), int(1));
    }

    #[test]
    fn count_loop_accepts_bools_only_with_the_ints_flag() {
        let buf = count_loop();
        let mut env = FakeEnv::default();
        frame(&mut env, &[int(3), Value::TRUE.to_bits(), int(0)]);
        let exit = exit_of(run(&buf, &mut env, &config(1000)).expect("runs"));
        assert_eq!(exit.at, IrRef(REF_BIAS + 2));
        assert_eq!(exit.snapno, 0);
        assert!(exit.slots.is_empty());
    }

    #[test]
    fn iteration_limit() {
        let buf = count_loop();
        let mut env = FakeEnv::default();
        frame(&mut env, &[int(1_000_000), int(0), int(0)]);
        let outcome = run(&buf, &mut env, &config(5)).expect("runs");
        assert_eq!(outcome, Outcome::Limit { iterations: 5 });
    }

    /// One-instruction traces over two constants: the result's boxed value, or `None` when the
    /// guard failed.
    fn binary(op: IrOp, t: IrType, a: IrRef, b: IrRef, mut buf: IrBuf) -> Option<u64> {
        let guard = op.info().guard_allowed();
        let ty = if op.info().guard_required() || (guard && t == IrType::INT) {
            t.guarded()
        } else {
            t
        };
        buf.snapshot(0, 1, 0, 0, &[]).expect("room");
        let r = buf.emit(op, ty, a.0, b.0).expect("room");
        buf.snapshot(1, 1, 0, 0, &[SnapEntry::new(0, r, 0)])
            .expect("room");
        verify(&buf, None).expect("verifies");
        let mut env = FakeEnv::default();
        let exit = exit_of(run(&buf, &mut env, &config(1)).expect("runs"));
        match exit.kind {
            ExitKind::End => Some(exit.slots[0].bits),
            _ => None,
        }
    }

    fn int_op(op: IrOp, a: i64, b: i64) -> Option<i64> {
        let mut buf = IrBuf::new(1, 0, 0, 0);
        let (ka, kb) = (buf.kint(a).expect("room"), buf.kint(b).expect("room"));
        binary(op, IrType::INT, ka, kb, buf).map(|bits| Value::from_bits(bits).as_int())
    }

    fn flt_op(op: IrOp, a: f64, b: f64) -> u64 {
        let mut buf = IrBuf::new(1, 0, 0, 0);
        let (ka, kb) = (buf.kflt(a).expect("room"), buf.kflt(b).expect("room"));
        binary(op, IrType::FLT, ka, kb, buf).expect("no guard")
    }

    #[test]
    fn python_int_semantics() {
        // Values checked against CPython: -7 // 2 == -4, -7 % 2 == 1, 7 // -2 == -4,
        // 7 % -2 == -1, -7 % -2 == -1, 6 << 3 == 48, -9 >> 1 == -5.
        assert_eq!(int_op(IrOp::FLOORDIV, -7, 2), Some(-4));
        assert_eq!(int_op(IrOp::MOD, -7, 2), Some(1));
        assert_eq!(int_op(IrOp::FLOORDIV, 7, -2), Some(-4));
        assert_eq!(int_op(IrOp::MOD, 7, -2), Some(-1));
        assert_eq!(int_op(IrOp::MOD, -7, -2), Some(-1));
        assert_eq!(int_op(IrOp::FLOORDIV, 7, 0), None);
        assert_eq!(int_op(IrOp::MOD, 7, 0), None);
        assert_eq!(int_op(IrOp::FLOORDIV, Value::INT_MIN, -1), None);
        assert_eq!(int_op(IrOp::MUL, -7, -3), Some(21));
        assert_eq!(int_op(IrOp::MUL, 1 << 23, 1 << 23), Some(Value::INT_MIN));
        assert_eq!(int_op(IrOp::MULOV, 1 << 23, 1 << 22), Some(1 << 45));
        assert_eq!(int_op(IrOp::MULOV, 1 << 23, 1 << 23), None);
        assert_eq!(
            int_op(IrOp::MULOV, -(1 << 23), 1 << 23),
            Some(Value::INT_MIN)
        );
        assert_eq!(int_op(IrOp::ADDOV, Value::INT_MAX, 1), None);
        assert_eq!(int_op(IrOp::SUBOV, Value::INT_MIN, 1), None);
        assert_eq!(int_op(IrOp::SUBOV, 5, 7), Some(-2));
        assert_eq!(int_op(IrOp::BAND, -6, 3), Some(2));
        assert_eq!(int_op(IrOp::BXOR, -6, 3), Some(-7));
        assert_eq!(int_op(IrOp::MIN, 3, -2), Some(-2));
        assert_eq!(int_op(IrOp::MAX, 3, -2), Some(3));
    }

    #[test]
    fn the_product_error_is_exact() {
        // (1 + e)^2 = 1 + 2e + e^2: the product rounds e^2 away, and `MULERR` is it.
        let e = f64::EPSILON;
        assert_eq!(flt_op(IrOp::MULERR, 1.0 + e, 1.0 + e), (e * e).to_bits());
        assert_eq!(flt_op(IrOp::MULERR, 1.0 + e, 1.0 - e), (-(e * e)).to_bits());
        assert_eq!(flt_op(IrOp::MULERR, 3.0, 0.5), 0.0f64.to_bits());
        let (a, b) = (0.1f64, 0.3f64);
        assert_eq!(flt_op(IrOp::MULERR, a, b), a.mul_add(b, -(a * b)).to_bits());
    }

    /// `a op b` on wide ints (`i64`): the Python int an exit restores, or `None` when the
    /// guard failed.
    fn wide_op(op: IrOp, a: i64, b: i64) -> Option<i64> {
        let mut buf = IrBuf::new(1, 0, 0, 0);
        let (ka, kb) = (buf.ki64(a).expect("room"), buf.ki64(b).expect("room"));
        buf.snapshot(0, 1, 0, 0, &[]).expect("room");
        let r = buf
            .emit(op, IrType::I64.guarded(), ka.0, kb.0)
            .expect("room");
        buf.snapshot(1, 1, 0, 0, &[SnapEntry::new(0, r, 0)])
            .expect("room");
        verify(&buf, None).expect("verifies");
        let mut env = FakeEnv::default();
        let exit = exit_of(run(&buf, &mut env, &config(1)).expect("runs"));
        (exit.kind == ExitKind::End).then(|| {
            let slot = exit.slots[0];
            if slot.big {
                slot.bits as i64
            } else {
                Value::from_bits(slot.bits).as_int()
            }
        })
    }

    #[test]
    fn wide_int_semantics() {
        // CPython: 1664525 * 4294967295 == 7149080436709875 (beyond the immediate range),
        // -(2**63) // -1 overflows 64 bits, -(2**63) % -1 == 0, -7 // 2 == -4, -7 % 2 == 1.
        assert_eq!(
            wide_op(IrOp::MULOV, 1_664_525, 4_294_967_295),
            Some(7_149_080_436_709_875)
        );
        assert_eq!(wide_op(IrOp::MULOV, 1 << 32, 1 << 31), None);
        assert_eq!(wide_op(IrOp::ADDOV, i64::MAX, 1), None);
        assert_eq!(wide_op(IrOp::SUBOV, i64::MIN, 1), None);
        assert_eq!(
            wide_op(IrOp::ADDOV, Value::INT_MAX, 1),
            Some(Value::INT_MAX + 1)
        );
        assert_eq!(wide_op(IrOp::FLOORDIV, i64::MIN, -1), None);
        assert_eq!(wide_op(IrOp::MOD, i64::MIN, -1), Some(0));
        assert_eq!(wide_op(IrOp::FLOORDIV, -7, 2), Some(-4));
        assert_eq!(wide_op(IrOp::MOD, -7, 2), Some(1));
        assert_eq!(wide_op(IrOp::MOD, 7, 0), None);
        assert_eq!(wide_op(IrOp::PSHL, 1, 62), Some(1 << 62));
        assert_eq!(wide_op(IrOp::PSHL, 1, 63), None);
        assert_eq!(wide_op(IrOp::PSAR, -(1 << 50), 3), Some(-(1 << 47)));
        assert_eq!(wide_op(IrOp::PSAR, 5, -1), None);
    }

    /// chaos's `Random.next`: `(1664525 * state + 1013904223) % 4294967296`, widened to `i64`
    /// and narrowed back by a guarded `CONV`.
    const LCG: &str = "trace 1 start 0
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 i64 KI64 1664525
k K006 i64 KI64 1013904223
k K008 i64 KI64 4294967296
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 0 top 2 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #0 #0x1
0003 i64 CONV 0002 int.i64
0004 > i64 MULOV K004 0003
snap 1 ins 0005 pc 1 top 2 depth 0 flags 0 count 0 mcofs 0 [ 1:0004 ]
0005 > i64 ADDOV 0004 K006
0006 > i64 MOD 0005 K008
0007 > int CONV 0006 i64.int
snap 2 ins 0008 pc 2 top 2 depth 0 flags 0 count 0 mcofs 0 [ 0:0007 ]
";

    #[test]
    fn chaos_lcg_runs_wide_and_restores_big_temporaries() {
        let buf = parse(LCG).expect("parses");
        verify(&buf, None).expect("verifies");
        let mut env = FakeEnv::default();
        frame(&mut env, &[int(4_294_967_295)]);
        let exit = exit_of(run(&buf, &mut env, &config(1)).expect("runs"));
        // CPython: (1664525 * 4294967295 + 1013904223) % 4294967296 == 1012239698.
        assert_eq!(exit.kind, ExitKind::End);
        assert_eq!(slot(&exit, 0), int(1_012_239_698));
        // A guard failing after the multiply restores the product as a big int.
        let failing = LCG.replace("k K008 i64 KI64 4294967296", "k K008 i64 KI64 0");
        let buf = parse(&failing).expect("parses");
        verify(&buf, None).expect("verifies");
        frame(&mut env, &[int(4_294_967_295)]);
        let exit = exit_of(run(&buf, &mut env, &config(1)).expect("runs"));
        assert_eq!((exit.kind, exit.snapno), (ExitKind::Guard, 1));
        let product = exit
            .slots
            .iter()
            .find(|value| value.slot == 1)
            .expect("product");
        assert!(product.big);
        assert_eq!(product.bits as i64, 7_149_080_436_709_875);
    }

    #[test]
    fn callg_cannot_write_back_a_wide_int() {
        let text = LCG.replace(
            "snap 2 ins 0008 pc 2 top 2 depth 0 flags 0 count 0 mcofs 0 [ 0:0007 ]\n",
            "k K010 u32 K32 1\nsnap 2 ins 0008 pc 1 top 2 depth 0 flags 0 count 0 mcofs 0 [ 1:0005 ]\n0008 nil CALLG K010 #0\n",
        );
        let buf = parse(&text).expect("parses");
        let error = verify(&buf, None).expect_err("wide int in a CALLG snapshot");
        assert!(
            error.to_string().contains("CALLG snapshot holds an i64"),
            "{error}"
        );
    }

    #[test]
    fn python_shifts() {
        let shift = |op: IrOp, a: i64, count: i64| {
            let mut buf = IrBuf::new(1, 0, 0, 0);
            let (ka, kb) = (buf.kint(a).expect("room"), buf.ki64(count).expect("room"));
            binary(op, IrType::INT, ka, kb, buf).map(|bits| Value::from_bits(bits).as_int())
        };
        assert_eq!(shift(IrOp::PSHL, 6, 3), Some(48));
        assert_eq!(shift(IrOp::PSHL, 1, 46), None);
        assert_eq!(shift(IrOp::PSHL, -1, 46), Some(Value::INT_MIN));
        assert_eq!(shift(IrOp::PSHL, 0, 1000), Some(0));
        assert_eq!(shift(IrOp::PSHL, 3, -1), None);
        assert_eq!(shift(IrOp::PSAR, -9, 1), Some(-5));
        assert_eq!(shift(IrOp::PSAR, -9, 500), Some(-1));
        assert_eq!(shift(IrOp::PSAR, 9, 500), Some(0));
        assert_eq!(shift(IrOp::PSAR, 9, -1), None);
    }

    #[test]
    fn float_semantics() {
        assert_eq!(f(flt_op(IrOp::ADD, 0.1, 0.2)), 0.1 + 0.2);
        assert_eq!(f(flt_op(IrOp::DIV, 1.0, 0.0)), f64::INFINITY);
        let nan = flt_op(IrOp::SUB, f64::INFINITY, f64::INFINITY);
        assert!(Value::from_bits(nan).is_float());
        assert_eq!(nan & 0x000f_ffff_ffff_ffff, 0x0008_0000_0000_0000);
        // Python: min(nan, 1.0) is nan, min(1.0, nan) is 1.0, max(0.0, -0.0) is 0.0.
        assert!(f(flt_op(IrOp::MIN, f64::NAN, 1.0)).is_nan());
        assert_eq!(f(flt_op(IrOp::MIN, 1.0, f64::NAN)), 1.0);
        assert_eq!(flt_op(IrOp::MAX, 0.0, -0.0), 0.0_f64.to_bits());
        assert_eq!(flt_op(IrOp::MIN, 0.0, -0.0), 0.0_f64.to_bits());
    }

    #[test]
    fn float_compares_respect_nan() {
        let holds = |op: IrOp, a: f64, b: f64| {
            let mut buf = IrBuf::new(1, 0, 0, 0);
            let (ka, kb) = (buf.kflt(a).expect("room"), buf.kflt(b).expect("room"));
            buf.snapshot(0, 0, 0, 0, &[]).expect("room");
            buf.emit(op, IrType::NIL.guarded(), ka.0, kb.0)
                .expect("room");
            let mut env = FakeEnv::default();
            exit_of(run(&buf, &mut env, &config(1)).expect("runs")).kind == ExitKind::End
        };
        assert!(!holds(IrOp::LT, f64::NAN, 1.0));
        assert!(holds(IrOp::UGE, f64::NAN, 1.0));
        assert!(holds(IrOp::ULT, f64::NAN, 1.0));
        assert!(!holds(IrOp::EQ, f64::NAN, f64::NAN));
        assert!(holds(IrOp::NE, f64::NAN, f64::NAN));
        assert!(holds(IrOp::LE, 1.0, 1.0));
        assert!(holds(IrOp::EQ, 0.0, -0.0));
    }

    #[test]
    fn conversions() {
        let conv = |src: IrType, dst: IrType, k: fn(&mut IrBuf) -> IrRef| {
            let mut buf = IrBuf::new(1, 0, 0, 0);
            let ka = k(&mut buf);
            let mode = crate::ir::ops::conv_mode(src, dst);
            let t = if crate::ir::ops::conv_guard(mode) == Some(true) {
                dst.guarded()
            } else {
                dst
            };
            buf.snapshot(0, 1, 0, 0, &[]).expect("room");
            let r = buf.emit(IrOp::CONV, t, ka.0, mode).expect("room");
            buf.snapshot(1, 1, 0, 0, &[SnapEntry::new(0, r, 0)])
                .expect("room");
            let mut env = FakeEnv::default();
            let exit = exit_of(run(&buf, &mut env, &config(1)).expect("runs"));
            (exit.kind == ExitKind::End).then(|| exit.slots[0].bits)
        };
        assert_eq!(
            conv(IrType::INT, IrType::FLT, |b| b.kint(-3).expect("room")),
            Some((-3.0_f64).to_bits())
        );
        assert_eq!(
            conv(IrType::FLT, IrType::INT, |b| b.kflt(4.0).expect("room")),
            Some(int(4))
        );
        assert_eq!(
            conv(IrType::FLT, IrType::INT, |b| b.kflt(2.5).expect("room")),
            None
        );
        assert_eq!(
            conv(IrType::FLT, IrType::INT, |b| b.kflt(1e300).expect("room")),
            None
        );
    }

    #[test]
    fn list_item_through_fields_and_bounds() {
        // A fake list at 0x2000: len 2, items at 0x3000.
        let text = "trace 1 start 0
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 7 top 2 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > list SLOAD #0 #0x1
0003 > int SLOAD #1 #0x1
0004 i64 CONV 0003 int.i64
0005 i64 FLOAD 0002 list.len
0006 > nil ABC 0005 0004
0007 ptr FLOAD 0002 list.items
0008 ptr AREF 0007 0004
0009 > flt ALOAD 0008
snap 1 ins 0010 pc 8 top 3 depth 0 flags 0 count 0 mcofs 0 [ 2:0009 ]
";
        let buf = parse(text).expect("parses");
        verify(&buf, None).expect("verifies");
        let mut env = FakeEnv::default();
        let list = Value::from_bits(crate::ir::types::box_bits(IrType::LIST, 0x2000).expect("box"));
        env.store(0x2000 + 16, Width::W64, 2);
        env.store(0x2000 + 32, Width::W64, 0x3000);
        env.store(0x3000, Width::W64, Value::from_f64(1.5).to_bits());
        env.store(0x3008, Width::W64, Value::from_f64(2.5).to_bits());
        frame(&mut env, &[list.to_bits(), int(1)]);
        let exit = exit_of(run(&buf, &mut env, &config(1)).expect("runs"));
        assert_eq!(exit.kind, ExitKind::End);
        assert_eq!(slot(&exit, 2), Value::from_f64(2.5).to_bits());
        frame(&mut env, &[list.to_bits(), int(2)]);
        let exit = exit_of(run(&buf, &mut env, &config(1)).expect("runs"));
        assert_eq!(exit.kind, ExitKind::Guard);
        assert_eq!(exit.at, IrRef(REF_BIAS + 6));
    }

    #[test]
    fn hash_decided_table_probe_takes_the_first_equal_hash_and_never_exits() {
        // As below, with the `Hash` matching mode (bits 24-25 = 2).
        let text = "trace 1 start 0
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 ptr KPTR 0x2000
k K006 ptr KPTR 0x3000
k K008 i64 KI64 3
k K010 u32 K32 34603013
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 0 top 1 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 val SLOAD #0 #0x0
0003 nil CARG K004 0002
0004 nil CARG 0003 K008
0005 nil CARG 0004 K008
0006 nil CARG 0005 K010
0007 > i64 TPROBE K006 0006
0008 > int CONV 0007 i64.int
snap 1 ins 0009 pc 1 top 1 depth 0 flags 0 count 0 mcofs 0 [ 0:0008 ]
";
        let buf = parse(text).expect("parses");
        verify(&buf, None).expect("verifies");
        let mut env = FakeEnv::default();
        // Entry 1 has the query's hash but other key bits (a distinct equal BigInt).
        frame(&mut env, &[int(13)]);
        env.store(0x200c, Width::W32, 0);
        env.store(0x2000, Width::W32, 1);
        env.store(0x2004, Width::W32, u64::from(u32::MAX));
        env.store(0x3010, Width::W64, 7);
        env.store(0x3020, Width::W64, int(12));
        env.store(0x3030, Width::W64, 3);
        let hit = exit_of(run(&buf, &mut env, &config(1)).expect("runs"));
        assert_eq!((hit.kind, slot(&hit, 0)), (ExitKind::End, int(1)));

        // No entry with the hash before the empty slot 1: a definite miss.
        env.store(0x3030, Width::W64, 5);
        let miss = exit_of(run(&buf, &mut env, &config(1)).expect("runs"));
        assert_eq!((miss.kind, slot(&miss, 0)), (ExitKind::End, int(-1)));
    }

    #[test]
    fn table_probe_wraps_and_distinguishes_empty_from_a_collision() {
        let text = "trace 1 start 0
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 ptr KPTR 0x2000
k K006 ptr KPTR 0x3000
k K008 i64 KI64 3
k K010 u32 K32 1048581
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 0 top 1 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 val SLOAD #0 #0x0
0003 nil CARG K004 0002
0004 nil CARG 0003 K008
0005 nil CARG 0004 K008
0006 nil CARG 0005 K010
0007 > i64 TPROBE K006 0006
0008 > int CONV 0007 i64.int
snap 1 ins 0009 pc 1 top 1 depth 0 flags 0 count 0 mcofs 0 [ 0:0008 ]
";
        let buf = parse(text).expect("parses");
        verify(&buf, None).expect("verifies");
        let mut env = FakeEnv::default();
        frame(&mut env, &[int(12)]);
        // Home slot 3 holds a different hash. Wrap to slot 0, which holds entry 1.
        env.store(0x200c, Width::W32, 0);
        env.store(0x2000, Width::W32, 1);
        env.store(0x3010, Width::W64, 7);
        env.store(0x3020, Width::W64, int(12));
        env.store(0x3030, Width::W64, 3);
        let hit = exit_of(run(&buf, &mut env, &config(1)).expect("runs"));
        assert_eq!((hit.kind, slot(&hit, 0)), (ExitKind::End, int(1)));

        frame(&mut env, &[int(13)]);
        let collision = exit_of(run(&buf, &mut env, &config(1)).expect("runs"));
        assert_eq!(
            (collision.kind, collision.at),
            (ExitKind::Guard, IrRef(REF_BIAS + 7))
        );

        env.store(0x2000, Width::W32, u64::from(u32::MAX));
        let miss = exit_of(run(&buf, &mut env, &config(1)).expect("runs"));
        assert_eq!((miss.kind, slot(&miss, 0)), (ExitKind::End, int(-1)));

        // Bucket mode preserves the actual slot, not the entry index. When the
        // tag proves identity equality, even a different live key with the same
        // hash is skipped. Probe from 3 through 0 to the empty bucket 1.
        let modes = 1048581 | (1 << 24) | (1 << 26);
        let bucket = parse(&text.replace("K32 1048581", &format!("K32 {modes}"))).expect("parses");
        env.store(0x2000, Width::W32, 1);
        env.store(0x2004, Width::W32, u64::from(u32::MAX));
        let miss = exit_of(run(&bucket, &mut env, &config(1)).expect("runs"));
        assert_eq!((miss.kind, slot(&miss, 0)), (ExitKind::End, int(-2)));
        frame(&mut env, &[int(12)]);
        let hit = exit_of(run(&bucket, &mut env, &config(1)).expect("runs"));
        assert_eq!((hit.kind, slot(&hit, 0)), (ExitKind::End, int(0)));
    }

    #[test]
    fn calls_errchk_and_callg() {
        let text = "trace 1 start 0
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 int KINT 5
k K006 u32 K32 9
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 9 top 2 depth 0 flags 0 count 0 mcofs 0 [ 1:K004 ]
0002 val SLOAD #0 #0x0
0003 nil CARG 0002 K004
0004 val CALLS 0003 call:3
snap 1 ins 0005 pc 9 top 2 depth 0 flags 0 count 0 mcofs 0 [ 1:K004 ]
0005 > nil ERRCHK 0004
0006 nil CALLG K006 #0
snap 2 ins 0007 pc 10 top 2 depth 0 flags 1 count 0 mcofs 0 [ ]
0007 ptr FLOAD 0001 th.pc
0008 > nil EQ 0007 0007
";
        let buf = parse(text).expect("parses");
        verify(&buf, None).expect("verifies");
        let mut env = FakeEnv {
            call_result: Value::NONE.to_bits(),
            ..FakeEnv::default()
        };
        frame(&mut env, &[int(7), int(0)]);
        let exit = exit_of(run(&buf, &mut env, &config(1)).expect("runs"));
        assert_eq!(exit.kind, ExitKind::End);
        assert!(exit.sync && exit.slots.is_empty());
        assert_eq!(env.calls, vec![(3, vec![int(7), 5_u64 << 17])]);
        assert_eq!(env.steps, vec![9]);
        // CALLG wrote the snapshot's slot 1 back first.
        assert_eq!(env.load(BASE + 8, Width::W64), int(5));
        let mut raising = FakeEnv {
            call_result: Value::ERR.to_bits(),
            ..FakeEnv::default()
        };
        frame(&mut raising, &[int(7), int(0)]);
        let exit = exit_of(run(&buf, &mut raising, &config(1)).expect("runs"));
        assert_eq!(exit.kind, ExitKind::Raise);
        assert_eq!(exit.snapno, 1);
        assert!(raising.steps.is_empty());
    }

    #[test]
    fn dict_absence_guard_probes_past_dummies_but_not_equal_hashes() {
        let buf = parse("trace 1 start 0
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 ptr KPTR 0x2000
k K006 ptr KPTR 0x3000
k K008 i64 KI64 1
k K010 i64 KI64 7
k K012 u32 K32 20
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 0 top 1 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 val SLOAD #0 #0x0
0003 nil CARG K006 0002
0004 nil CARG 0003 K008
0005 nil CARG 0004 K010
0006 nil CARG 0005 K012
0007 > i64 DPROBE K004 0006
snap 1 ins 0008 pc 1 top 1 depth 0 flags 0 count 0 mcofs 0 [ ]
").expect("absence probe");
        verify(&buf, None).unwrap();
        let mut env = FakeEnv::default();
        frame(&mut env, &[int(1)]);
        // Probe sequence 1 -> 6 -> 7: deleted bucket, live entry, empty bucket.
        env.store(0x3001, Width::W8, 254);
        env.store(0x3006, Width::W8, 0);
        env.store(0x3007, Width::W8, 255);
        env.store(0x2000, Width::W64, 9);
        env.store(0x2008, Width::W64, int(9));
        let outcome = |env: &mut FakeEnv| exit_of(run(&buf, env, &config(1)).unwrap()).kind;
        assert_eq!(outcome(&mut env), ExitKind::End);
        env.store(0x2000, Width::W64, 1);
        env.store(0x2008, Width::W64, Value::from_f64(1.0).to_bits());
        assert_eq!(outcome(&mut env), ExitKind::Guard, "equal numeric key with a different tag");
        env.store(0x2008, Width::W64, int(1));
        assert_eq!(outcome(&mut env), ExitKind::Guard, "key is present");
    }

    #[test]
    fn stores_box_and_barrier() {
        let mut buf = IrBuf::new(1, 0, 0, 0);
        let k = buf.kflt(1.5).expect("room");
        buf.snapshot(0, 1, 0, 0, &[]).expect("room");
        let obj = buf
            .emit(
                IrOp::SLOAD,
                IrType::OBJ.guarded(),
                0,
                crate::ir::ops::SLOAD_TYPECHECK,
            )
            .expect("room");
        let iref = buf.emit(IrOp::IREF, IrType::PTR, obj.0, 1).expect("room");
        buf.emit(IrOp::ISTORE, IrType::NIL, iref.0, k.0)
            .expect("room");
        buf.emit(IrOp::OBAR, IrType::NIL, obj.0, 0).expect("room");
        buf.emit(IrOp::POLL, IrType::NIL.guarded(), 0, 0)
            .expect("room");
        verify(&buf, None).expect("verifies");
        let mut env = FakeEnv::default();
        let object = crate::ir::types::box_bits(IrType::OBJ, 0x4000).expect("box");
        frame(&mut env, &[object]);
        let exit = exit_of(run(&buf, &mut env, &config(1)).expect("runs"));
        assert_eq!(exit.kind, ExitKind::End);
        assert_eq!(env.load(0x4000 + 24, Width::W64), 1.5_f64.to_bits());
        assert_eq!(env.barriers, vec![0x4000]);
        env.store(TH + 16, Width::W32, 1);
        let exit = exit_of(run(&buf, &mut env, &config(1)).expect("runs"));
        assert_eq!(exit.kind, ExitKind::Guard);
    }
    #[test]
    fn a_failed_allocation_exits_through_its_snapshot() {
        let text = "trace 1 start 0
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 3 top 2 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 val SLOAD #0 #0x0
snap 1 ins 0003 pc 4 top 2 depth 0 flags 0 count 0 mcofs 0 [ 1:0002 ]
0003 > tuple NEWTUPLE #2
snap 2 ins 0004 pc 5 top 2 depth 0 flags 0 count 0 mcofs 0 [ 1:0003 ]
";
        let buf = parse(text).expect("parses");
        verify(&buf, None).expect("verifies");
        let mut env = FakeEnv {
            out_of_memory: true,
            ..FakeEnv::default()
        };
        frame(&mut env, &[int(7)]);
        let exit = exit_of(run(&buf, &mut env, &config(10)).expect("runs"));
        assert_eq!(exit.kind, ExitKind::Guard);
        assert_eq!(exit.at, IrRef(REF_BIAS + 3));
        assert_eq!(exit.pc, 4);
        assert_eq!(slot(&exit, 1), int(7));
    }
}
