//! Structural checks of a trace's IR: SSA order, operand modes, type rules, guards covered by
//! snapshots, well-formed constants and snapshots (jit-ir.md §1–§6).

use core::fmt;

use crate::ir::field::FieldKind;
use crate::ir::ops::{
    SLOAD_INTS, SLOAD_MASK, SLOAD_TYPECHECK, UNBOX_INTS, XLOAD_MASK, XLOAD_VALUE, XLOAD_WIDTH,
    conv_dst, conv_guard, conv_src,
};
use crate::ir::{
    CallInfo, Effects, Field, IrBuf, IrIns, IrOp, IrRef, IrType, OpClass, Operand, REF_BIAS,
    SnapEntry,
};

/// Where a verification failure is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Location {
    /// The trace as a whole.
    Trace,
    /// A constant slot.
    Const(IrRef),
    /// An instruction.
    Ins(IrRef),
    /// A snapshot.
    Snap(u32),
}

/// A verification failure.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct VerifyError {
    /// Where.
    pub location: Location,
    /// What is wrong.
    pub message: String,
}

impl fmt::Display for VerifyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.location {
            Location::Trace => write!(f, "trace: {}", self.message),
            Location::Const(r) => write!(f, "K{:03}: {}", r.const_number(), self.message),
            Location::Ins(r) => write!(f, "{:04}: {}", r.ins_number(), self.message),
            Location::Snap(n) => write!(f, "snap {n}: {}", self.message),
        }
    }
}

/// Shorthand for a failure message.
type Res = Result<(), String>;

/// Fails with `message` unless `ok`.
fn ensure(ok: bool, message: impl FnOnce() -> String) -> Res {
    if ok { Ok(()) } else { Err(message()) }
}

/// Checks `buf`; with `calls`, call ids, argument counts, effects and result types are checked
/// against the call table too.
pub fn verify(buf: &IrBuf, calls: Option<&[CallInfo]>) -> Result<(), VerifyError> {
    let consts = buf.const_refs();
    let fail = |location| move |message| VerifyError { location, message };
    for &r in &consts {
        check_const(buf, r).map_err(fail(Location::Const(r)))?;
    }
    let checker = Checker {
        buf,
        consts: &consts,
        calls,
    };
    let loop_ref = checker.find_loop().map_err(fail(Location::Trace))?;
    for r in buf.inst_refs() {
        checker
            .check_ins(r, loop_ref)
            .map_err(fail(Location::Ins(r)))?;
    }
    for n in 0..buf.snaps().len() as u32 {
        checker.check_snap(n).map_err(fail(Location::Snap(n)))?;
    }
    if cfg!(debug_assertions) {
        checker.check_frame_slots().map_err(fail(Location::Trace))?;
    }
    Ok(())
}

/// True for instructions after which a collection may have run, which refills the value stack
/// above the loop frame's top with `None` (`abi::Thread::high_water`): calls and allocations.
const fn is_gc_point(op: IrOp) -> bool {
    matches!(
        op,
        IrOp::CALLN
            | IrOp::CALLL
            | IrOp::CALLA
            | IrOp::CALLS
            | IrOp::CALLG
            | IrOp::NEWTUPLE
            | IrOp::NEWLIST
            | IrOp::NEWOBJ
    )
}

/// The lowest base slot of a function frame marker of snapshot `entries`, and its value entries
/// that restore slots (those before any generator marker).
fn frame_slots(entries: &[SnapEntry]) -> (Option<u32>, Vec<SnapEntry>) {
    let mut base: Option<u32> = None;
    let mut values = Vec::new();
    let mut index = 0;
    while let Some(entry) = entries.get(index) {
        if entry.is_gen() {
            break;
        }
        if entry.is_frame() {
            base = Some(base.map_or(entry.slot(), |b| b.min(entry.slot())));
            index += 2;
        } else {
            values.push(*entry);
            index += 1;
        }
    }
    (base, values)
}

/// One constant slot.
fn check_const(buf: &IrBuf, r: IrRef) -> Res {
    let ins = buf.ins(r);
    let op = ins.op();
    let t = ins.t;
    ensure(IrOp::from_u8(ins.o) == Some(op), || {
        "bad opcode byte".to_owned()
    })?;
    ensure(op.info().class == OpClass::Const, || {
        format!("{} in the constant area", op.name())
    })?;
    ensure(t.base() == t, || "flags on a constant".to_owned())?;
    let fixed = [
        (IrRef::NONE, IrType::NONE),
        (IrRef::FALSE, IrType::FALSE),
        (IrRef::TRUE, IrType::TRUE),
    ];
    let fixed_type = fixed.iter().find(|(at, _)| *at == r).map(|(_, t)| *t);
    match fixed_type {
        Some(expected) => {
            return ensure(op == IrOp::KPRI && t == expected, || {
                "fixed constant slot holds the wrong constant".to_owned()
            });
        }
        None => ensure(op != IrOp::KPRI, || {
            "KPRI outside the fixed slots".to_owned()
        })?,
    }
    let payload = buf.payload(r);
    match op {
        IrOp::K32 => {
            let bits = ins.op1 as u32 | ((ins.op2 as u32) << 16);
            let fits = match t {
                IrType::I32 | IrType::U32 => true,
                IrType::U16 => bits <= 0xffff,
                IrType::U8 => bits <= 0xff,
                _ => false,
            };
            ensure(fits, || format!("K32 of type {} holds {bits}", t.name()))
        }
        IrOp::KINT => ensure(
            t == IrType::INT && crate::ir::types::int_raw(payload as i64).is_some(),
            || "KINT out of the immediate range or mistyped".to_owned(),
        ),
        IrOp::KFLT => ensure(
            t == IrType::FLT && crate::ir::types::canonical_f64(payload) == payload,
            || "KFLT not canonical or mistyped".to_owned(),
        ),
        IrOp::KOBJ => ensure(
            t.is_heap() && payload != 0 && payload <= abi::Value::PAYLOAD_MASK,
            || "KOBJ with a bad address or type".to_owned(),
        ),
        IrOp::KPTR => ensure(t == IrType::PTR, || "KPTR must be ptr".to_owned()),
        IrOp::KVAL => ensure(t == IrType::VAL, || "KVAL must be val".to_owned()),
        IrOp::KI64 => ensure(t == IrType::I64, || "KI64 must be i64".to_owned()),
        _ => ensure(ins.op1 == 0 && ins.op2 == 0, || {
            "operands on a constant".to_owned()
        }),
    }
}

/// Raw integer types and ints, the operands of bit operations.
const fn is_bitwise(t: IrType) -> bool {
    t.base().0 == IrType::INT.0 || t.is_raw_int()
}

/// Types the ordering compares accept.
const fn is_ordered(t: IrType) -> bool {
    matches!(t.base().0, 5 | 6 | 15..=20)
}

/// The shared state of one verification.
struct Checker<'a> {
    /// The trace.
    buf: &'a IrBuf,
    /// Constant instruction slots.
    consts: &'a [IrRef],
    /// The call table, when given.
    calls: Option<&'a [CallInfo]>,
}

impl Checker<'_> {
    /// Debug check of virtual frames' slots against collections (jit-ir.md §5.7): slots at or
    /// above the lowest frame marker's base live above the loop frame's top, where a
    /// collection writes `None`. After the first call or allocation, no `SLOAD` reads such a
    /// slot, and every later snapshot with frame markers lists each such slot the trace
    /// `SLOAD`s (it cannot rely on memory to restore it).
    fn check_frame_slots(&self) -> Res {
        let snaps = self.buf.snaps();
        let mut lowest: Option<u32> = None;
        for n in 0..snaps.len() as u32 {
            if let (Some(base), _) = frame_slots(self.buf.snap_entries(n)) {
                lowest = Some(lowest.map_or(base, |b| b.min(base)));
            }
        }
        let Some(lowest) = lowest else {
            return Ok(());
        };
        let Some(first_gc) = self.buf.inst_refs().find(|r| is_gc_point(self.buf.op(*r))) else {
            return Ok(());
        };
        let loaded: Vec<(IrRef, u32)> = self
            .buf
            .inst_refs()
            .filter(|r| self.buf.op(*r) == IrOp::SLOAD)
            .map(|r| (r, u32::from(self.buf.ins(r).op1)))
            .collect();
        for &(r, slot) in &loaded {
            ensure(r < first_gc || slot < lowest, || {
                format!(
                    "{:04}: SLOAD of frame slot {slot} after the GC point {:04}",
                    r.ins_number(),
                    first_gc.ins_number()
                )
            })?;
        }
        for (n, snap) in snaps.iter().enumerate() {
            if snap.ins <= first_gc || snap.is_sync() {
                continue;
            }
            let (Some(base), values) = frame_slots(self.buf.snap_entries(n as u32)) else {
                continue;
            };
            let missing = loaded.iter().find(|&&(r, slot)| {
                r < snap.ins
                    && slot >= base
                    && slot < u32::from(snap.topslot)
                    && !values.iter().any(|entry| entry.slot() == slot)
            });
            if let Some(&(r, slot)) = missing {
                return Err(format!(
                    "snap {n}: frame slot {slot} (SLOAD {:04}) left to memory after the GC point {:04}",
                    r.ins_number(),
                    first_gc.ins_number()
                ));
            }
        }
        Ok(())
    }

    /// The single `LOOP` instruction, if any.
    fn find_loop(&self) -> Result<Option<IrRef>, String> {
        let mut found = None;
        for r in self.buf.inst_refs() {
            if self.buf.op(r) == IrOp::LOOP {
                ensure(found.is_none(), || "more than one LOOP".to_owned())?;
                found = Some(r);
            }
        }
        ensure(self.buf.op(IrRef::BASE) == IrOp::BASE, || {
            "slot 0000 is not BASE".to_owned()
        })?;
        ensure(self.buf.op(IrRef::TH) == IrOp::TH, || {
            "slot 0001 is not TH".to_owned()
        })?;
        Ok(found)
    }

    /// The base type of `r`.
    fn ty(&self, r: u16) -> IrType {
        self.buf.ty(IrRef(r)).base()
    }

    /// A valid reference operand of the instruction at `at`.
    fn check_ref(&self, value: u16, at: IrRef) -> Res {
        if value < REF_BIAS {
            ensure(self.consts.contains(&IrRef(value)), || {
                format!("operand {value:#06x} is not a constant")
            })
        } else {
            ensure(value < at.0, || {
                format!("operand {:04} is not defined before", value - REF_BIAS)
            })
        }
    }

    /// One operand by mode.
    fn check_operand(&self, mode: Operand, value: u16, at: IrRef, optional: bool) -> Res {
        match mode {
            Operand::Ref if optional && value == 0 => Ok(()),
            Operand::Ref => self.check_ref(value, at),
            Operand::Lit | Operand::Cst => {
                ensure(value < REF_BIAS, || format!("literal {value} too large"))
            }
            Operand::No => ensure(value == 0, || "unused operand is not zero".to_owned()),
        }
    }

    /// One instruction.
    fn check_ins(&self, r: IrRef, loop_ref: Option<IrRef>) -> Res {
        let ins = self.buf.ins(r);
        let op = IrOp::from_u8(ins.o).ok_or_else(|| format!("bad opcode byte {}", ins.o))?;
        let info = op.info();
        ensure(info.class != OpClass::Const, || {
            "constant in the instruction area".to_owned()
        })?;
        ensure(ins.t.is_valid(), || "bad type".to_owned())?;
        let fixed =
            (r == IrRef::BASE) == (op == IrOp::BASE) && (r == IrRef::TH) == (op == IrOp::TH);
        ensure(fixed, || "BASE and TH only at 0000 and 0001".to_owned())?;
        let optional_args = op.is_call();
        self.check_operand(info.op1, ins.op1, r, optional_args)?;
        self.check_operand(info.op2, ins.op2, r, false)?;
        let guard_required = info.guard_required()
            || (matches!(op, IrOp::NEG | IrOp::ABS) && ins.t.base() == IrType::INT);
        if ins.t.is_guard() {
            ensure(info.guard_allowed(), || {
                format!("{} cannot be a guard", op.name())
            })?;
            ensure(self.buf.snapshot_at(r).is_some(), || {
                "guard without a snapshot".to_owned()
            })?;
        } else {
            ensure(!guard_required, || {
                format!("{} needs the guard bit", op.name())
            })?;
        }
        self.check_types(r, op, ins, loop_ref)
    }

    /// Type rules per opcode.
    fn check_types(&self, r: IrRef, op: IrOp, ins: IrIns, loop_ref: Option<IrRef>) -> Res {
        let t = ins.t.base();
        let (a, b) = (self.ty(ins.op1), self.ty(ins.op2));
        let name = op.name();
        let same = |allowed: bool| {
            ensure(allowed && a == t && b == t, || {
                format!("{name} {} {} -> {}", a.name(), b.name(), t.name())
            })
        };
        let nil = || ensure(t == IrType::NIL, || format!("{name} has no result"));
        match op {
            IrOp::LT
            | IrOp::GE
            | IrOp::LE
            | IrOp::GT
            | IrOp::ULT
            | IrOp::UGE
            | IrOp::ULE
            | IrOp::UGT => {
                nil()?;
                ensure(a == b && is_ordered(a), || {
                    format!("{name} on {} and {}", a.name(), b.name())
                })
            }
            IrOp::EQ | IrOp::NE => {
                nil()?;
                ensure(a == b && a != IrType::NIL, || {
                    format!("{name} on {} and {}", a.name(), b.name())
                })
            }
            IrOp::ABC => {
                nil()?;
                ensure(a == IrType::I64 && b == IrType::I64, || {
                    "ABC needs i64 operands".to_owned()
                })
            }
            IrOp::ERRCHK => {
                nil()?;
                ensure(a == IrType::VAL, || "ERRCHK needs a val".to_owned())?;
                self.check_own_snapshot(r)
            }
            IrOp::POLL | IrOp::NOP | IrOp::USE | IrOp::LOOP => nil(),
            IrOp::BASE | IrOp::TH => ensure(t == IrType::PTR, || format!("{name} is ptr")),
            IrOp::PHI => {
                let loop_ref = loop_ref.ok_or_else(|| "PHI without LOOP".to_owned())?;
                ensure(r > loop_ref, || "PHI before LOOP".to_owned())?;
                ensure(ins.op1 >= REF_BIAS && ins.op1 < loop_ref.0, || {
                    "PHI's first operand must be defined before LOOP".to_owned()
                })?;
                same(true)
            }
            IrOp::RENAME => {
                nil()?;
                ensure((ins.op2 as usize) < self.buf.snaps().len(), || {
                    "RENAME of a missing snapshot".to_owned()
                })
            }
            IrOp::ADD | IrOp::SUB if t == IrType::PTR => {
                ensure(a == IrType::PTR && b == IrType::I64, || {
                    format!("{name} on ptr needs ptr and i64")
                })
            }
            IrOp::ADD | IrOp::SUB => same(matches!(t.0, 5 | 6 | 16 | 17)),
            IrOp::MUL => same(t == IrType::FLT || t == IrType::I64),
            IrOp::DIV => same(t == IrType::FLT),
            IrOp::NEG | IrOp::ABS => ensure(matches!(t.0, 5 | 6 | 16) && a == t, || {
                format!("{name} on {}", a.name())
            }),
            IrOp::MIN | IrOp::MAX => same(matches!(t.0, 5 | 6 | 16)),
            IrOp::FPMATH => ensure(
                t == IrType::FLT && a == IrType::FLT && ins.op2 <= crate::ir::ops::FPM_SQRT,
                || "FPMATH needs flt and a known function".to_owned(),
            ),
            // `i64`: a wide Python int (jit-ir.md §2.1).
            IrOp::ADDOV | IrOp::SUBOV | IrOp::MULOV | IrOp::FLOORDIV | IrOp::MOD => {
                same(t == IrType::INT || t == IrType::I64)
            }
            IrOp::BAND | IrOp::BOR | IrOp::BXOR => same(is_bitwise(t)),
            IrOp::BNOT => ensure((t == IrType::INT || t == IrType::I64) && a == t, || {
                "BNOT on int or i64".to_owned()
            }),
            IrOp::BSHL | IrOp::BSHR | IrOp::BSAR => ensure(
                (t.is_raw_int() || t == IrType::PTR) && a == t && b == IrType::I64,
                || format!("{name} needs a raw value and an i64 count"),
            ),
            IrOp::PSHL | IrOp::PSAR => ensure(
                (t == IrType::INT || t == IrType::I64) && a == t && b == IrType::I64,
                || format!("{name} needs an int or i64 and an i64 count"),
            ),
            IrOp::CONV => self.check_conv(ins),
            IrOp::BOX => ensure(t == IrType::VAL && a.is_value() && a != IrType::VAL, || {
                format!("BOX of {}", a.name())
            }),
            IrOp::UNBOX => ensure(
                a == IrType::VAL
                    && t.is_value()
                    && t != IrType::VAL
                    && (ins.op2 == 0 || (ins.op2 == UNBOX_INTS && t == IrType::INT)),
                || format!("UNBOX of {} to {}", a.name(), t.name()),
            ),
            IrOp::FREF => {
                ensure(t == IrType::PTR, || "FREF is ptr".to_owned())?;
                self.check_field_object(ins).map(|_| ())
            }
            IrOp::AREF => ensure(
                t == IrType::PTR && a == IrType::PTR && b == IrType::I64,
                || "AREF needs ptr and i64".to_owned(),
            ),
            IrOp::IREF => ensure(
                t == IrType::PTR && (a == IrType::OBJ || a == IrType::PTR),
                || "IREF needs an obj".to_owned(),
            ),
            IrOp::SLOAD => Self::check_sload(ins),
            IrOp::FLOAD => self.check_fload(ins),
            IrOp::ALOAD | IrOp::ILOAD => {
                let want = if op == IrOp::ALOAD {
                    IrOp::AREF
                } else {
                    IrOp::IREF
                };
                ensure(self.buf.op(ins.ref1()) == want, || {
                    format!("{name} needs a {}", want.name())
                })?;
                Self::check_value_load(ins.t)
            }
            IrOp::XLOAD => self.check_xload(ins),
            IrOp::FSTORE | IrOp::ASTORE | IrOp::ISTORE | IrOp::XSTORE => self.check_store(op, ins),
            IrOp::OBAR => {
                nil()?;
                ensure(a.is_heap(), || "OBAR needs a heap object".to_owned())
            }
            IrOp::NEWTUPLE => {
                ensure(t == IrType::TUPLE, || "NEWTUPLE is tuple".to_owned())?;
                self.check_alloc_snapshot(r)
            }
            IrOp::NEWLIST => {
                ensure(t == IrType::LIST, || "NEWLIST is list".to_owned())?;
                self.check_alloc_snapshot(r)
            }
            IrOp::NEWOBJ => {
                ensure(
                    t == IrType::OBJ && self.buf.op(ins.ref1()) == IrOp::KOBJ,
                    || "NEWOBJ is obj of a KOBJ type".to_owned(),
                )?;
                self.check_alloc_snapshot(r)
            }
            IrOp::CARG => ensure(t == IrType::NIL && b != IrType::NIL, || {
                "CARG is nil with a typed argument".to_owned()
            }),
            IrOp::CALLN | IrOp::CALLL | IrOp::CALLA | IrOp::CALLS => self.check_call(r, op, ins),
            IrOp::CALLG => {
                nil()?;
                ensure(self.buf.op(ins.ref1()) == IrOp::K32, || {
                    "CALLG needs a K32 pc".to_owned()
                })?;
                let n = self
                    .buf
                    .snapshot_at(r)
                    .ok_or_else(|| "CALLG without a snapshot".to_owned())?;
                // The step writes the frame back as `Value`s: a wide int is boxed by a helper
                // first (jit-ir.md §2.1).
                let wide = self
                    .buf
                    .snap_entries(n)
                    .iter()
                    .any(|entry| !entry.is_frame() && self.ty(entry.value().0) == IrType::I64);
                ensure(!wide, || "CALLG snapshot holds an i64".to_owned())
            }
            IrOp::KPRI
            | IrOp::K32
            | IrOp::KINT
            | IrOp::KFLT
            | IrOp::KOBJ
            | IrOp::KPTR
            | IrOp::KVAL
            | IrOp::KI64 => Err("constant in the instruction area".to_owned()),
        }
    }

    /// An `ERRCHK` at `r` is the only guard of its snapshot, which starts at `r` (the exit kind
    /// is per snapshot).
    fn check_own_snapshot(&self, r: IrRef) -> Res {
        let n = self
            .buf
            .snapshot_at(r)
            .ok_or_else(|| "ERRCHK without a snapshot".to_owned())?;
        ensure(self.buf.snaps()[n as usize].ins == r, || {
            "ERRCHK must start its own snapshot".to_owned()
        })?;
        let end = self
            .buf
            .snaps()
            .get(n as usize + 1)
            .map_or_else(|| self.buf.nins(), |next| next.ins);
        let shared = (r.0 + 1..end.0).any(|other| self.buf.ty(IrRef(other)).is_guard());
        ensure(!shared, || {
            "ERRCHK shares its snapshot with another guard".to_owned()
        })
    }

    /// The exit of the allocation at `r` re-executes its bytecode, so nothing between its
    /// snapshot's first instruction and `r` changes state the interpreter sees: no store
    /// (except into an allocation of that stretch) and no `CALLS`/`CALLG`.
    fn check_alloc_snapshot(&self, r: IrRef) -> Res {
        let n = self
            .buf
            .snapshot_at(r)
            .ok_or_else(|| "allocation without a snapshot".to_owned())?;
        let start = self.buf.snaps()[n as usize].ins;
        for other in start.0..r.0 {
            let ins = self.buf.ins(IrRef(other));
            let fresh = crate::ir::sunk::store_target(self.buf, ins)
                .is_some_and(|(owner, _)| owner >= start);
            let changes = match ins.op() {
                IrOp::FSTORE | IrOp::ASTORE | IrOp::ISTORE | IrOp::XSTORE => !fresh,
                IrOp::CALLS | IrOp::CALLG => true,
                _ => false,
            };
            ensure(!changes, || {
                format!(
                    "{:04} changes state inside the snapshot of allocation {:04}",
                    other - REF_BIAS,
                    r.0 - REF_BIAS
                )
            })?;
        }
        Ok(())
    }

    /// `CONV` mode, operand and guard.
    fn check_conv(&self, ins: IrIns) -> Res {
        let guard = conv_guard(ins.op2).ok_or_else(|| format!("bad CONV mode {:#x}", ins.op2))?;
        ensure(self.ty(ins.op1) == conv_src(ins.op2), || {
            "CONV operand type".to_owned()
        })?;
        ensure(ins.t.base() == conv_dst(ins.op2), || {
            "CONV result type".to_owned()
        })?;
        ensure(ins.t.is_guard() == guard, || {
            (if guard {
                "CONV needs the guard bit"
            } else {
                "CONV cannot be a guard"
            })
            .to_owned()
        })
    }

    /// The object operand of `FREF`/`FLOAD` for its field.
    fn check_field_object(&self, ins: IrIns) -> Result<Field, String> {
        let field = Field::from_u16(ins.op2).ok_or_else(|| format!("bad field {}", ins.op2))?;
        if field.is_thread() {
            ensure(ins.op1 == IrRef::TH.0, || {
                "thread fields take TH".to_owned()
            })?;
        } else {
            let a = self.ty(ins.op1);
            ensure(a.is_heap() || a == IrType::PTR, || {
                format!("{} of a {}", field.name(), a.name())
            })?;
        }
        Ok(field)
    }

    /// A typed load of a `Value`: guarded unless `val`.
    fn check_value_load(t: IrType) -> Res {
        let base = t.base();
        ensure(base.is_value(), || {
            format!("load of a {} from a Value", base.name())
        })?;
        ensure(!(base == IrType::VAL && t.is_guard()), || {
            "a val load needs no guard".to_owned()
        })
    }

    /// `SLOAD` flags against the type.
    fn check_sload(ins: IrIns) -> Res {
        let t = ins.t;
        ensure(ins.op2 & !SLOAD_MASK == 0, || "bad SLOAD flags".to_owned())?;
        Self::check_value_load(t)?;
        let typecheck = ins.op2 & SLOAD_TYPECHECK != 0;
        ensure(typecheck == t.is_guard(), || {
            "SLOAD typecheck flag and guard bit differ".to_owned()
        })?;
        ensure(ins.op2 & SLOAD_INTS == 0 || t.base() == IrType::INT, || {
            "SLOAD ints flag on a non-int".to_owned()
        })
    }

    /// `FLOAD` field kind against the type.
    fn check_fload(&self, ins: IrIns) -> Res {
        let field = self.check_field_object(ins)?;
        if field.kind() == FieldKind::Val {
            Self::check_value_load(ins.t)
        } else {
            // (The `PHI` flag marks a loop-carried operand, whatever the load.)
            let t = IrType(ins.t.0 & !IrType::PHI);
            ensure(t == field.kind().ir_type(), || {
                format!(
                    "{} loads as {}",
                    field.name(),
                    field.kind().ir_type().name()
                )
            })
        }
    }

    /// `XLOAD` flags against the type.
    fn check_xload(&self, ins: IrIns) -> Res {
        ensure(self.ty(ins.op1) == IrType::PTR, || {
            "XLOAD needs a ptr".to_owned()
        })?;
        ensure(ins.op2 & !XLOAD_MASK == 0, || "bad XLOAD flags".to_owned())?;
        let width = 1_u32 << (ins.op2 & XLOAD_WIDTH);
        if ins.op2 & XLOAD_VALUE != 0 {
            ensure(width == 8, || "a Value is 8 bytes".to_owned())?;
            Self::check_value_load(ins.t)
        } else {
            ensure(
                ins.t.is_raw() && !ins.t.is_guard() && ins.t.width() == width,
                || "XLOAD type and width differ".to_owned(),
            )
        }
    }

    /// Stores: reference kind and stored value.
    fn check_store(&self, op: IrOp, ins: IrIns) -> Res {
        ensure(ins.t.base() == IrType::NIL, || {
            "stores have no result".to_owned()
        })?;
        let value = self.ty(ins.op2);
        match op {
            IrOp::FSTORE => {
                ensure(self.buf.op(ins.ref1()) == IrOp::FREF, || {
                    "FSTORE needs an FREF".to_owned()
                })?;
                let field = Field::from_u16(self.buf.ins(ins.ref1()).op2)
                    .ok_or_else(|| "FSTORE through a bad field".to_owned())?;
                ensure(!field.readonly(), || {
                    format!("{} is read-only", field.name())
                })?;
                if field.kind() == FieldKind::Val {
                    ensure(value.is_value(), || "Value field needs a value".to_owned())
                } else {
                    ensure(value == field.kind().ir_type(), || {
                        "raw field type".to_owned()
                    })
                }
            }
            IrOp::ASTORE | IrOp::ISTORE => {
                let want = if op == IrOp::ASTORE {
                    IrOp::AREF
                } else {
                    IrOp::IREF
                };
                ensure(self.buf.op(ins.ref1()) == want, || {
                    format!("needs a {}", want.name())
                })?;
                ensure(value.is_value(), || "items hold values".to_owned())
            }
            _ => {
                ensure(self.ty(ins.op1) == IrType::PTR, || {
                    "XSTORE needs a ptr".to_owned()
                })?;
                ensure(value != IrType::NIL, || "XSTORE of nothing".to_owned())
            }
        }
    }

    /// Helper calls against the call table.
    fn check_call(&self, r: IrRef, op: IrOp, ins: IrIns) -> Res {
        let Some(calls) = self.calls else {
            return Ok(());
        };
        let info = calls
            .get(ins.op2 as usize)
            .ok_or_else(|| format!("call id {} not in the table", ins.op2))?;
        ensure(info.effects.call_op() == op, || {
            format!(
                "{} must be called with {}",
                info.name,
                info.effects.call_op().name()
            )
        })?;
        ensure(info.ret == ins.t.base(), || {
            format!("{} returns {}", info.name, info.ret.name())
        })?;
        let mut args = usize::from(ins.op1 != 0);
        let mut cursor = ins.ref1();
        while cursor.0 != 0 && !cursor.is_const() && self.buf.op(cursor) == IrOp::CARG {
            args += 1;
            cursor = self.buf.ins(cursor).ref1();
        }
        ensure(args == info.ir_args(), || {
            format!(
                "{} takes {} arguments, got {args}",
                info.name,
                info.ir_args()
            )
        })?;
        if info.effects.contains(Effects::RAISE) {
            let next = self.buf.ins(IrRef(r.0 + 1));
            ensure(next.op() == IrOp::ERRCHK && next.op1 == r.0, || {
                format!("{} may raise: ERRCHK must follow", info.name)
            })?;
        }
        Ok(())
    }

    /// One snapshot.
    fn check_snap(&self, n: u32) -> Res {
        let snaps = self.buf.snaps();
        let snap = snaps[n as usize];
        ensure(
            snap.ins >= IrRef::FIRST && snap.ins <= self.buf.nins(),
            || "snapshot outside the instructions".to_owned(),
        )?;
        if let Some(previous) = n.checked_sub(1) {
            ensure(snaps[previous as usize].ins <= snap.ins, || {
                "snapshots out of order".to_owned()
            })?;
        }
        let entries = self.buf.snap_entries(n);
        ensure(entries.len() == snap.nent as usize, || {
            "snapshot map truncated".to_owned()
        })?;
        let mut frames = 0_u32;
        let mut in_gen = false;
        let mut index = 0;
        while let Some(entry) = entries.get(index) {
            let value = entry.value();
            if entry.is_frame() {
                ensure(index + 1 < entries.len(), || {
                    "frame marker without data".to_owned()
                })?;
                // Function frames come first; generator markers (one per inlined generator
                // frame, each consumed by the body before it) are innermost.
                ensure(!in_gen || entry.is_gen(), || {
                    "a generator marker must be the innermost".to_owned()
                })?;
                if entry.is_gen() {
                    in_gen = true;
                    self.check_gen_marker(value, snap.ins)?;
                } else {
                    frames += 1;
                    ensure(
                        self.buf.op(value) == IrOp::KOBJ && self.ty(value.0) == IrType::FUNC,
                        || "frame marker needs a KOBJ func".to_owned(),
                    )?;
                }
                index += 2;
                continue;
            }
            // Entries after a generator marker are image slots, which `topslot` does not bound.
            let topslot = (!in_gen).then_some(snap.topslot);
            self.check_snap_value(*entry, snap.ins, topslot)?;
            index += 1;
        }
        ensure(frames == u32::from(snap.depth), || {
            format!("depth {} but {frames} frame markers", snap.depth)
        })
    }

    /// The object of a generator marker in a snapshot covering instructions from `ins`: a
    /// heap-typed constant or an instruction before the snapshot (jit-ir.md §5.8).
    fn check_gen_marker(&self, value: IrRef, ins: IrRef) -> Res {
        if value.is_const() {
            ensure(self.consts.contains(&value), || {
                "generator marker is not a constant".to_owned()
            })?;
        } else {
            ensure(value < ins, || {
                format!(
                    "generator {:04} defined after the snapshot",
                    value.ins_number()
                )
            })?;
        }
        ensure(self.ty(value.0).is_heap(), || {
            "generator marker needs a heap object".to_owned()
        })
    }

    /// One value entry of a snapshot covering instructions from `ins` (slots below `topslot`
    /// when given).
    fn check_snap_value(&self, entry: SnapEntry, ins: IrRef, topslot: Option<u16>) -> Res {
        let value = entry.value();
        if value.is_const() {
            ensure(self.consts.contains(&value), || {
                "entry is not a constant".to_owned()
            })?;
        } else {
            ensure(value < ins, || {
                format!("entry {:04} defined after the snapshot", value.ins_number())
            })?;
        }
        // An `i64` entry is a wide Python int (jit-ir.md §2.1).
        let t = self.ty(value.0);
        ensure(t.is_value() || t == IrType::I64, || {
            format!("entry of type {} cannot be restored", t.name())
        })?;
        if let Some(topslot) = topslot {
            ensure(entry.slot() < u32::from(topslot), || {
                format!("slot {} at or above topslot {topslot}", entry.slot())
            })?;
        }
        if entry.is_sink() {
            ensure(
                matches!(
                    self.buf.op(value),
                    IrOp::NEWTUPLE | IrOp::NEWLIST | IrOp::NEWOBJ
                ),
                || "SINK entry is not an allocation".to_owned(),
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::{ArgKind, parse::parse};

    /// Parses `body` after a fixed header and the three fixed constants.
    fn ir(body: &str) -> IrBuf {
        let text = format!(
            "trace 1 start 0\nk K001 none KPRI\nk K002 false KPRI\nk K003 true KPRI\n{body}"
        );
        parse(&text).expect("parses")
    }

    /// The verifier's message for `body`, or `ok`.
    fn check(body: &str) -> String {
        match verify(&ir(body), None) {
            Ok(()) => "ok".to_owned(),
            Err(error) => error.to_string(),
        }
    }

    const PROLOGUE: &str = "k K004 int KINT 1\n0000 ptr BASE #0 #0\n0001 ptr TH\n";

    #[test]
    fn accepts_a_loop() {
        let body = format!(
            "{PROLOGUE}snap 0 ins 0002 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]\n\
0002 > int SLOAD #1 #0x1\n\
0003 > + int ADDOV 0002 K004\n\
0004 > nil LOOP\n\
0005 > int ADDOV 0003 K004\n\
0006 int PHI 0003 0005\n"
        );
        assert_eq!(check(&body), "ok");
    }

    #[test]
    fn rejects_bad_ir() {
        let snap = "snap 0 ins 0002 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]\n";
        let cases = [
            (
                format!("{PROLOGUE}0002 > int SLOAD #1 #0x1\n"),
                "0002: guard without a snapshot",
            ),
            (
                format!("{PROLOGUE}{snap}0002 int SLOAD #1 #0x1\n"),
                "0002: SLOAD typecheck flag and guard bit differ",
            ),
            (
                format!("{PROLOGUE}{snap}0002 int ADDOV K004 K004\n"),
                "0002: ADDOV needs the guard bit",
            ),
            (
                format!("{PROLOGUE}{snap}0002 int ADD 0003 K004\n0003 nil NOP\n"),
                "0002: operand 0003 is not defined before",
            ),
            (
                format!("{PROLOGUE}{snap}0002 flt ADD K004 K004\n"),
                "0002: ADD int int -> flt",
            ),
            (
                format!("{PROLOGUE}{snap}0002 int PHI K004 K004\n"),
                "0002: PHI without LOOP",
            ),
            (
                format!("{PROLOGUE}{snap}0002 tuple NEWTUPLE #1\n"),
                "0002: NEWTUPLE needs the guard bit",
            ),
            (
                format!(
                    "k K004 i64 KI64 1\n0000 ptr BASE #0 #0\n0001 ptr TH\n{snap}\
0002 > list SLOAD #0 #0x1\n0003 ptr FREF 0002 list.len\n0004 nil FSTORE 0003 K004\n\
0005 > tuple NEWTUPLE #1\n"
                ),
                "0005: 0004 changes state inside the snapshot of allocation 0005",
            ),
            (
                format!("{PROLOGUE}0002 i64 FLOAD 0000 th.pc\n"),
                "0002: thread fields take TH",
            ),
            (
                format!("{PROLOGUE}{snap}0002 > ptr FLOAD 0001 th.pc\n"),
                "0002: th.pc loads as ptr",
            ),
            (
                format!(
                    "{PROLOGUE}snap 0 ins 0002 pc 4 top 1 depth 0 flags 0 count 0 mcofs 0 [ 2:K004 ]\n"
                ),
                "snap 0: slot 2 at or above topslot 1",
            ),
            (
                format!(
                    "{PROLOGUE}snap 0 ins 0002 pc 4 top 9 depth 1 flags 0 count 0 mcofs 0 [ ]\n"
                ),
                "snap 0: depth 1 but 0 frame markers",
            ),
        ];
        for (body, expected) in cases {
            assert_eq!(check(&body), expected, "{body}");
        }
    }

    #[test]
    fn generator_markers() {
        let head = format!(
            "{PROLOGUE}snap 0 ins 0002 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]\n\
0002 > obj SLOAD #1 #0x1\n\
0003 > int SLOAD #2 #0x1\n"
        );
        let snap = |entries: &str| {
            format!(
                "{head}snap 1 ins 0004 pc 7 top 3 depth 0 flags 0 count 0 mcofs 0 [ {entries} ]\n"
            )
        };
        // Image slots after the marker are not bounded by `topslot`; depth does not count it.
        assert_eq!(check(&snap("1:0002 G:0002/9/40 30:0003")), "ok");
        // A generator consumed by another generator's body: nested markers.
        assert_eq!(check(&snap("G:0002/9/40 30:0003 G:0002/12/5 4:0003")), "ok");
        assert_eq!(
            check(&snap("G:0003/9/40")),
            "snap 1: generator marker needs a heap object"
        );
        assert_eq!(
            check(&snap("G:0002/9/40 F2:K004/0/9/0/0")),
            "snap 1: a generator marker must be the innermost"
        );
        assert_eq!(
            check(&snap("30:0003")),
            "snap 1: slot 30 at or above topslot 3"
        );
    }

    #[test]
    fn frame_slots_are_not_read_from_memory_after_a_gc_point() {
        if !cfg!(debug_assertions) {
            return;
        }
        let head = format!("{PROLOGUE}k K006 func KOBJ 0x1000\n");
        let marker = "F4:K006/0/9/0/0";
        // A virtual frame's slot loaded after an allocation.
        let late = format!(
            "{head}snap 0 ins 0002 pc 4 top 9 depth 0 flags 0 count 0 mcofs 0 [ ]\n\
0002 > tuple NEWTUPLE #1\n\
0003 > int SLOAD #5 #0x1\n\
snap 1 ins 0004 pc 5 top 9 depth 1 flags 0 count 0 mcofs 0 [ {marker} 5:0003 ]\n"
        );
        assert_eq!(
            check(&late),
            "trace: 0003: SLOAD of frame slot 5 after the GC point 0002"
        );
        // Loaded before it, then left out of a later snapshot.
        let early = |entries: &str| {
            format!(
                "{head}snap 0 ins 0002 pc 4 top 9 depth 0 flags 0 count 0 mcofs 0 [ ]\n\
0002 > int SLOAD #5 #0x1\n\
snap 1 ins 0003 pc 4 top 9 depth 0 flags 0 count 0 mcofs 0 [ ]\n\
0003 > tuple NEWTUPLE #1\n\
snap 2 ins 0004 pc 5 top 9 depth 1 flags 0 count 0 mcofs 0 [ {marker} {entries} ]\n"
            )
        };
        assert_eq!(
            check(&early("6:0002")),
            "trace: snap 2: frame slot 5 (SLOAD 0002) left to memory after the GC point 0003"
        );
        assert_eq!(check(&early("5:0002")), "ok");
        // Loop-frame slots below every frame's base are not concerned.
        let below = late
            .replace("SLOAD #5", "SLOAD #2")
            .replace("5:0003", "2:0003");
        assert_eq!(check(&below), "ok");
    }

    #[test]
    fn checks_constants() {
        let mut buf = IrBuf::new(1, 0, 0, 0);
        buf.kint(abi::Value::INT_MAX + 1).expect("room");
        let error = verify(&buf, None).expect_err("out of range");
        assert!(error.to_string().contains("KINT"));
    }

    #[test]
    fn checks_calls_against_the_table() {
        let calls = [CallInfo {
            name: "raise_one",
            addr: 0,
            args: &[ArgKind::Thread, ArgKind::Val],
            ret: IrType::VAL,
            effects: Effects::RAISE,
        }];
        let snap = "snap 0 ins 0002 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]\n";
        let good = ir(&format!(
            "{PROLOGUE}{snap}0002 val SLOAD #0 #0x0\n0003 val CALLN 0002 call:0\n\
snap 1 ins 0004 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]\n0004 > nil ERRCHK 0003\n"
        ));
        assert_eq!(verify(&good, Some(&calls)), Ok(()));
        let missing = ir(&format!(
            "{PROLOGUE}{snap}0002 val SLOAD #0 #0x0\n0003 val CALLN 0002 call:0\n"
        ));
        let error = verify(&missing, Some(&calls)).expect_err("no ERRCHK");
        assert!(error.to_string().contains("ERRCHK must follow"));
        let wrong_op = ir(&format!("{PROLOGUE}{snap}0002 val CALLS - call:0\n"));
        assert!(verify(&wrong_op, Some(&calls)).is_err());
    }
}
