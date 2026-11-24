//! The text form of a trace's IR (jit-ir.md §8), read back by [`crate::ir::parse`].

use core::fmt::Write as _;

use crate::ir::ops::{FPM_NAMES, conv_dst, conv_src};
use crate::ir::{CallId, Field, IrBuf, IrIns, IrOp, IrRef, IrType, Operand, SnapEntry, SnapShot};

/// The dump of `buf`: header, constants, then instructions with each snapshot before the first
/// instruction it covers.
pub fn dump(buf: &IrBuf) -> String {
    dump_with_id(buf, buf.id)
}

/// Dumps a native trace under its installed ID rather than its recording attempt number.
pub(crate) fn dump_with_id(buf: &IrBuf, id: u32) -> String {
    let mut out = String::new();
    let _ = write!(out, "trace {id} start {}", buf.start_pc);
    if buf.assembled {
        out.push_str(" asm");
    }
    if buf.sink_tags {
        out.push_str(" sink");
    }
    out.push('\n');
    for r in buf.const_refs() {
        dump_const(&mut out, buf, r);
    }
    let snaps = buf.snaps();
    let mut next_snap = 0;
    for r in buf.inst_refs() {
        while let Some(snap) = snaps.get(next_snap)
            && snap.ins <= r
        {
            dump_snap(&mut out, buf, next_snap, snap);
            next_snap += 1;
        }
        dump_ins(&mut out, buf, r);
    }
    while let Some(snap) = snaps.get(next_snap) {
        dump_snap(&mut out, buf, next_snap, snap);
        next_snap += 1;
    }
    out
}

/// The text of reference `r`: `Knnn` for constants, `nnnn` for instructions, `-` for none.
pub fn ref_text(r: IrRef) -> String {
    if r.0 == 0 {
        "-".to_owned()
    } else if r.is_const() {
        format!("K{:03}", r.const_number())
    } else {
        format!("{:04}", r.ins_number())
    }
}

/// Appends the flag tokens and the type name of `t`.
fn push_type(out: &mut String, t: IrType) {
    if t.is_guard() {
        out.push_str(" >");
    }
    if t.is_phi() {
        out.push_str(" +");
    }
    if t.is_marked() {
        out.push_str(" *");
    }
    out.push(' ');
    out.push_str(t.name());
}

/// Appends ` @r/s` in register mode (after sinking or assembly).
fn push_regsp(out: &mut String, buf: &IrBuf, ins: IrIns) {
    if buf.regsp_mode() {
        let _ = write!(out, " @{}/{}", ins.r(), ins.s());
    }
}

/// One constant line.
fn dump_const(out: &mut String, buf: &IrBuf, r: IrRef) {
    let ins = buf.ins(r);
    let op = ins.op();
    let _ = write!(out, "k K{:03}", r.const_number());
    push_type(out, ins.t);
    out.push(' ');
    out.push_str(op.name());
    match op {
        IrOp::KPRI => {}
        IrOp::K32 => {
            let bits = ins.op1 as u32 | ((ins.op2 as u32) << 16);
            if ins.t.base() == IrType::I32 {
                let _ = write!(out, " {}", bits as i32);
            } else {
                let _ = write!(out, " {bits}");
            }
        }
        IrOp::KINT | IrOp::KI64 => {
            let _ = write!(out, " {}", buf.payload(r) as i64);
        }
        _ => {
            let _ = write!(out, " {:#x}", buf.payload(r));
        }
    }
    push_regsp(out, buf, ins);
    out.push('\n');
}

/// The text of literal operand `value` of `op` (operand 1 or 2).
pub fn lit_text(op: IrOp, second: bool, value: u16) -> String {
    match (op, second) {
        (IrOp::FLOAD | IrOp::FREF, true) => match Field::from_u16(value) {
            Some(field) => field.name().to_owned(),
            None => format!("#{value}"),
        },
        (IrOp::CONV, true) => format!("{}.{}", conv_src(value).name(), conv_dst(value).name()),
        (IrOp::FPMATH, true) => match FPM_NAMES.get(value as usize) {
            Some(name) => (*name).to_owned(),
            None => format!("#{value}"),
        },
        (op, true) if op.is_call() => call_text(CallId(value)),
        (IrOp::SLOAD | IrOp::XLOAD, true) => format!("#{value:#x}"),
        _ => format!("#{value}"),
    }
}

/// The text of a call of `id`: `call:name` for a static helper, `call:N:name` for a typed
/// native entry (its id is assigned at run time and its name may repeat, so the id stays) and
/// `call:N` for an id the call table does not hold.
pub fn call_text(id: CallId) -> String {
    match crate::helpers::table().get(usize::from(id.0)) {
        Some(info) if crate::helpers::is_native(id) => format!("call:{}:{}", id.0, info.name),
        Some(info) => format!("call:{}", info.name),
        None => format!("call:{}", id.0),
    }
}

/// Appends the dump line of instruction `r` (with its newline); the trace listings
/// ([`crate::listing`]) annotate machine code with it.
pub fn dump_ins(out: &mut String, buf: &IrBuf, r: IrRef) {
    let ins = buf.ins(r);
    let op = ins.op();
    let info = op.info();
    let _ = write!(out, "{:04}", r.ins_number());
    push_type(out, ins.t);
    out.push(' ');
    out.push_str(op.name());
    for (mode, value, second) in [(info.op1, ins.op1, false), (info.op2, ins.op2, true)] {
        match mode {
            Operand::Ref => {
                out.push(' ');
                out.push_str(&ref_text(IrRef(value)));
            }
            Operand::Lit | Operand::Cst => {
                out.push(' ');
                out.push_str(&lit_text(op, second, value));
            }
            Operand::No => {}
        }
    }
    push_regsp(out, buf, ins);
    out.push('\n');
}

/// The text of the map words of a snapshot.
pub fn entries_text(entries: &[SnapEntry]) -> String {
    let mut out = String::new();
    let mut index = 0;
    while let Some(entry) = entries.get(index) {
        if !out.is_empty() {
            out.push(' ');
        }
        if entry.is_store() {
            let _ = write!(out, "S{}", ref_text(entry.store_object()));
            match entry.store_target() {
                crate::ir::StoreTarget::Field(id) => match crate::ir::Field::from_u16(id) {
                    Some(field) => {
                        let _ = write!(out, ".{}", field.name());
                    }
                    None => {
                        let _ = write!(out, ".#{id}");
                    }
                },
                crate::ir::StoreTarget::Inline(index) => {
                    let _ = write!(out, "#{index}");
                }
                crate::ir::StoreTarget::Image(slot) => {
                    let _ = write!(out, "@{slot}");
                }
                crate::ir::StoreTarget::DictInline(slot) => {
                    let _ = write!(out, "{{{slot}}}");
                }
                crate::ir::StoreTarget::DictWord(word) => {
                    let _ = write!(out, "[{word}]");
                }
            }
            let _ = write!(out, "={}", ref_text(entry.value()));
            if entry.is_sink() {
                out.push('~');
            }
            index += 1;
            continue;
        }
        if entry.is_gen() {
            let data = entries.get(index + 1).map_or(0, |word| word.0);
            let data = crate::ir::FrameData(data);
            let _ = write!(
                out,
                "G:{}/{}/{}",
                ref_text(entry.value()),
                data.resume(),
                data.nargs()
            );
            if entry.aux() != 0 || data.flags() != 0 {
                // The consumer's A and the `GEN` frame's flags (ADR 0117).
                let _ = write!(out, "/{}/{}", entry.aux(), data.flags());
            }
            index += 2;
        } else if entry.is_frame() {
            let data = entries.get(index + 1).map_or(0, |word| word.0);
            let data = crate::ir::FrameData(data);
            let _ = write!(
                out,
                "F{}:{}/{}/{}/{}/{}",
                entry.slot(),
                ref_text(entry.value()),
                entry.aux(),
                data.resume(),
                data.flags(),
                data.nargs()
            );
            index += 2;
        } else {
            let _ = write!(out, "{}:{}", entry.slot(), ref_text(entry.value()));
            if entry.is_norestore() {
                out.push('!');
            }
            if entry.is_sink() {
                out.push('~');
            }
            index += 1;
        }
    }
    out
}

/// One snapshot line.
fn dump_snap(out: &mut String, buf: &IrBuf, n: usize, snap: &SnapShot) {
    let entries = entries_text(buf.snap_entries(n as u32));
    let _ = writeln!(
        out,
        "snap {n} ins {:04} pc {} top {} depth {} flags {} count {} mcofs {} [ {}{}]",
        snap.ins.ins_number(),
        snap.pc,
        snap.topslot,
        snap.depth,
        snap.flags,
        snap.count,
        snap.mcofs,
        entries,
        if entries.is_empty() { "" } else { " " }
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::ops::{SLOAD_INTS, SLOAD_TYPECHECK};

    #[test]
    fn dumps_a_small_trace() {
        let mut buf = IrBuf::new(1, 4, 0, 0);
        let one = buf.kint(1).expect("room");
        buf.snapshot(4, 3, 0, 0, &[]).expect("room");
        let s = buf
            .emit(
                IrOp::SLOAD,
                IrType::INT.guarded(),
                1,
                SLOAD_TYPECHECK | SLOAD_INTS,
            )
            .expect("room");
        buf.emit(IrOp::ADDOV, IrType::INT.guarded(), s.0, one.0)
            .expect("room");
        let text = dump(&buf);
        let expected = "trace 1 start 4\n\
k K001 none KPRI\n\
k K002 false KPRI\n\
k K003 true KPRI\n\
k K004 int KINT 1\n\
0000 ptr BASE #0 #0\n\
0001 ptr TH\n\
snap 0 ins 0002 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]\n\
0002 > int SLOAD #1 #0x11\n\
0003 > int ADDOV 0002 K004\n";
        assert_eq!(text, expected);
    }

    #[test]
    fn literal_texts() {
        assert_eq!(
            lit_text(IrOp::FLOAD, true, Field::ListLen as u16),
            "list.len"
        );
        assert_eq!(
            lit_text(
                IrOp::CONV,
                true,
                crate::ir::ops::conv_mode(IrType::INT, IrType::FLT)
            ),
            "int.flt"
        );
        assert_eq!(lit_text(IrOp::FPMATH, true, 3), "sqrt");
        assert_eq!(lit_text(IrOp::CALLA, true, 7), "call:dict_get");
        assert_eq!(lit_text(IrOp::CALLA, true, 0x7fff), "call:32767");
        assert_eq!(lit_text(IrOp::SLOAD, false, 9), "#9");
    }

    #[test]
    fn frame_entries() {
        let entries = [
            SnapEntry::new(0, IrRef(0x8002), SnapEntry::NORESTORE),
            SnapEntry::frame(6, IrRef(0x7ff0), 2),
            SnapEntry(crate::ir::FrameData::new(41, 0, 1).0),
            SnapEntry::new(6, IrRef::NONE, SnapEntry::SINK),
            SnapEntry::generator(IrRef(0x8003)),
            SnapEntry(crate::ir::FrameData::new(17, 0, 5).0),
            SnapEntry::new(3, IrRef(0x8002), 0),
        ];
        assert_eq!(
            entries_text(&entries),
            "0:0002! F6:K016/2/41/0/1 6:K001~ G:0003/17/5 3:0002"
        );
        let stores = [
            SnapEntry::store(
                IrRef(0x8005),
                crate::ir::StoreTarget::Field(crate::ir::Field::RangeItCurrent as u16),
                IrRef(0x800c),
            ),
            SnapEntry::store(
                IrRef(0x8005),
                crate::ir::StoreTarget::Inline(3),
                IrRef(0x8002),
            ),
        ];
        assert_eq!(
            entries_text(&stores),
            "S0005.rangeit.current=0012 S0005#3=0002"
        );
    }
}
