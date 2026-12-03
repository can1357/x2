//! Reads the text form written by [`crate::ir::dump`] back into an [`IrBuf`] (jit-ir.md §8).

use core::fmt;

use crate::ir::ops::{FPM_NAMES, conv_mode};
use crate::ir::{
    Field, FrameData, IrBuf, IrIns, IrOp, IrRef, IrType, Operand, REF_BIAS, SnapEntry, SnapShot,
    StoreTarget,
};

/// A parse failure: the 1-based line and what was wrong.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ParseError {
    /// 1-based line number.
    pub line: usize,
    /// What was wrong.
    pub message: String,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}: {}", self.line, self.message)
    }
}

/// Shorthand for a failure on the current line.
type Res<T> = Result<T, String>;

/// Parses a dump. Blank lines and lines starting with `#` are ignored.
pub fn parse(text: &str) -> Result<IrBuf, ParseError> {
    let mut buf: Option<IrBuf> = None;
    for (index, line) in text.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let tokens: Vec<&str> = trimmed.split_whitespace().collect();
        let result = if buf.is_none() {
            header(&tokens).map(|parsed| {
                buf = Some(parsed);
            })
        } else if let Some(current) = buf.as_mut() {
            body_line(current, &tokens)
        } else {
            Ok(())
        };
        if let Err(message) = result {
            return Err(ParseError {
                line: index + 1,
                message,
            });
        }
    }
    buf.ok_or_else(|| ParseError {
        line: 0,
        message: "no trace header".to_owned(),
    })
}

/// `trace ID start PC [asm] [sink]`.
fn header(tokens: &[&str]) -> Res<IrBuf> {
    match tokens {
        ["trace", id, "start", pc, rest @ ..] => {
            let (assembled, sink_tags) = match rest {
                [] => (false, false),
                ["asm"] => (true, false),
                ["sink"] => (false, true),
                ["asm", "sink"] => (true, true),
                _ => return Err("unexpected tokens after the trace header".to_owned()),
            };
            Ok(IrBuf::empty(number(id)?, number(pc)?, assembled, sink_tags))
        }
        _ => Err("expected `trace ID start PC`".to_owned()),
    }
}

/// One line after the header.
fn body_line(buf: &mut IrBuf, tokens: &[&str]) -> Res<()> {
    match tokens.first() {
        Some(&"k") => const_line(buf, tokens.get(1..).unwrap_or_default()),
        Some(&"snap") => snap_line(buf, tokens.get(1..).unwrap_or_default()),
        Some(_) => ins_line(buf, tokens),
        None => Ok(()),
    }
}

/// A decimal or `0x` hexadecimal unsigned number.
fn number<T: TryFrom<u64>>(text: &str) -> Res<T> {
    let value = if let Some(hex) = text.strip_prefix("0x") {
        u64::from_str_radix(hex, 16)
    } else {
        text.parse::<u64>()
    }
    .map_err(|_| format!("bad number `{text}`"))?;
    T::try_from(value).map_err(|_| format!("number out of range `{text}`"))
}

/// A decimal signed number.
fn signed(text: &str) -> Res<i64> {
    text.parse::<i64>()
        .map_err(|_| format!("bad number `{text}`"))
}

/// A reference token: `Knnn`, `nnnn` or `-`.
fn reference(text: &str) -> Res<u16> {
    if text == "-" {
        Ok(0)
    } else if let Some(k) = text.strip_prefix('K') {
        let n: u16 = number(k)?;
        if n == 0 || n > REF_BIAS {
            return Err(format!("bad constant `{text}`"));
        }
        Ok(REF_BIAS - n)
    } else {
        let n: u16 = number(text)?;
        if n >= REF_BIAS {
            return Err(format!("bad instruction ref `{text}`"));
        }
        Ok(REF_BIAS + n)
    }
}

/// The flag tokens and type name at the start of `tokens`; returns the type and the rest.
fn flags_and_type<'a, 'b>(tokens: &'a [&'b str]) -> Res<(IrType, &'a [&'b str])> {
    let mut flags = 0;
    let mut rest = tokens;
    loop {
        match rest.first() {
            Some(&">") => flags |= IrType::GUARD,
            Some(&"+") => flags |= IrType::PHI,
            Some(&"*") => flags |= IrType::MARK,
            Some(name) => {
                let t = IrType::from_name(name).ok_or_else(|| format!("bad type `{name}`"))?;
                return Ok((t.with(flags), rest.get(1..).unwrap_or_default()));
            }
            None => return Err("missing type".to_owned()),
        }
        rest = rest.get(1..).unwrap_or_default();
    }
}

/// An optional trailing `@r/s` annotation: the operand tokens and the `prev` value.
fn split_regsp<'a, 'b>(buf: &IrBuf, tokens: &'a [&'b str]) -> Res<(&'a [&'b str], Option<u16>)> {
    if let Some((last, rest)) = tokens.split_last()
        && let Some(annotation) = last.strip_prefix('@')
    {
        if !buf.regsp_mode() {
            return Err("register annotation in a trace without register words".to_owned());
        }
        let (r, s) = annotation
            .split_once('/')
            .ok_or_else(|| format!("bad annotation `{last}`"))?;
        let (r, s): (u8, u16) = (number(r)?, number(s)?);
        if s > crate::ir::MAX_SPILL || (r >= 64 && !(0x80..0xc0).contains(&r)) {
            return Err(format!("bad annotation `{last}`"));
        }
        let mut word = IrIns::default();
        word.set_regsp(r, s);
        return Ok((rest, Some(word.prev)));
    }
    if buf.regsp_mode() {
        return Err("missing register annotation".to_owned());
    }
    Ok((tokens, None))
}

/// `k Knnn [flags] type OP [payload] [@r/s]`.
fn const_line(buf: &mut IrBuf, tokens: &[&str]) -> Res<()> {
    let (name, rest) = tokens
        .split_first()
        .ok_or_else(|| "missing constant number".to_owned())?;
    let expected = IrRef(buf.nk().0 - 1);
    if reference(name)? != expected.0 {
        return Err(format!(
            "constant `{name}` out of order (expected K{:03})",
            expected.const_number()
        ));
    }
    let (t, rest) = flags_and_type(rest)?;
    let (rest, prev) = split_regsp(buf, rest)?;
    let (op_name, args) = rest
        .split_first()
        .ok_or_else(|| "missing opcode".to_owned())?;
    let op = IrOp::from_name(op_name).ok_or_else(|| format!("bad opcode `{op_name}`"))?;
    let mut ins = IrIns::new(op, t, 0, 0);
    let payload = match (op, args) {
        (IrOp::KPRI, []) => None,
        (IrOp::K32, [value]) => {
            let bits = signed(value)? as u32;
            ins.op1 = bits as u16;
            ins.op2 = (bits >> 16) as u16;
            None
        }
        (IrOp::KINT | IrOp::KI64, [value]) => Some(signed(value)? as u64),
        (IrOp::KFLT | IrOp::KOBJ | IrOp::KPTR | IrOp::KVAL, [value]) => Some(number::<u64>(value)?),
        _ => return Err(format!("bad constant `{op_name}` or payload")),
    };
    if let Some(prev) = prev {
        ins.prev = prev;
    }
    buf.push_const_raw(ins, payload)
        .map(|_| ())
        .map_err(|error| error.to_string())
}

/// A literal operand of `op` (operand 2 when `second`).
fn literal(op: IrOp, second: bool, text: &str) -> Res<u16> {
    if let Some(raw) = text.strip_prefix('#') {
        let value: u16 = number(raw)?;
        if value >= REF_BIAS {
            return Err(format!("literal too large `{text}`"));
        }
        return Ok(value);
    }
    match (op, second) {
        (IrOp::FLOAD | IrOp::FREF, true) => Field::from_name(text)
            .map(|field| field as u16)
            .ok_or_else(|| format!("bad field `{text}`")),
        (IrOp::CONV, true) => {
            let (src, dst) = text
                .split_once('.')
                .ok_or_else(|| format!("bad conversion `{text}`"))?;
            let src = IrType::from_name(src).ok_or_else(|| format!("bad type `{src}`"))?;
            let dst = IrType::from_name(dst).ok_or_else(|| format!("bad type `{dst}`"))?;
            Ok(conv_mode(src, dst))
        }
        (IrOp::FPMATH, true) => FPM_NAMES
            .iter()
            .position(|name| *name == text)
            .map(|index| index as u16)
            .ok_or_else(|| format!("bad function `{text}`")),
        (op, true) if op.is_call() => call_id(text),
        _ => Err(format!("bad literal `{text}`")),
    }
}

/// A call operand: `call:name` of a static helper, or by id, `call:N` and `call:N:name` (a
/// typed native entry's name may repeat, so only its id identifies it).
fn call_id(text: &str) -> Res<u16> {
    let call = text
        .strip_prefix("call:")
        .ok_or_else(|| format!("bad call id `{text}`"))?;
    match call.split_once(':') {
        Some((id, _)) => number(id),
        None if call.starts_with(|c: char| c.is_ascii_digit()) => number(call),
        None => Ok(crate::helpers::static_id(call)
            .ok_or_else(|| format!("no helper named `{call}`"))?
            .0),
    }
}

/// `nnnn [flags] type OP operands [@r/s]`.
fn ins_line(buf: &mut IrBuf, tokens: &[&str]) -> Res<()> {
    let (name, rest) = tokens
        .split_first()
        .ok_or_else(|| "missing instruction number".to_owned())?;
    if reference(name)? != buf.nins().0 {
        return Err(format!(
            "instruction `{name}` out of order (expected {:04})",
            buf.nins().ins_number()
        ));
    }
    let (t, rest) = flags_and_type(rest)?;
    let (rest, prev) = split_regsp(buf, rest)?;
    let (op_name, args) = rest
        .split_first()
        .ok_or_else(|| "missing opcode".to_owned())?;
    let op = IrOp::from_name(op_name).ok_or_else(|| format!("bad opcode `{op_name}`"))?;
    let info = op.info();
    let mut args = args.iter();
    let mut operand = |mode: Operand, second: bool| -> Res<u16> {
        match mode {
            Operand::No => Ok(0),
            Operand::Ref => reference(args.next().ok_or_else(|| "missing operand".to_owned())?),
            Operand::Lit | Operand::Cst => literal(
                op,
                second,
                args.next().ok_or_else(|| "missing operand".to_owned())?,
            ),
        }
    };
    let op1 = operand(info.op1, false)?;
    let op2 = operand(info.op2, true)?;
    if args.next().is_some() {
        return Err("too many operands".to_owned());
    }
    let mut ins = IrIns::new(op, t, op1, op2);
    if let Some(prev) = prev {
        ins.prev = prev;
    }
    buf.push_ins_raw(ins)
        .map(|_| ())
        .map_err(|error| error.to_string())
}

/// One snapshot entry token (frame and generator markers yield two words).
fn entry(text: &str, out: &mut Vec<SnapEntry>) -> Res<()> {
    if let Some(store) = text.strip_prefix('S') {
        let bad = || format!("bad deferred store `{text}`");
        let (place, value) = store.split_once('=').ok_or_else(bad)?;
        let (value, sunk) = match value.strip_suffix('~') {
            Some(value) => (value, true),
            None => (value, false),
        };
        let (object, target) = if let Some((object, field)) = place.split_once('.') {
            let field = Field::from_name(field).ok_or_else(bad)?;
            (object, StoreTarget::Field(field as u16))
        } else if let Some((object, slot)) = place.split_once('@') {
            (object, StoreTarget::Image(number(slot)?))
        } else if let Some((object, rest)) = place.split_once('{') {
            let slot = rest.strip_suffix('}').ok_or_else(bad)?;
            (object, StoreTarget::DictInline(number(slot)?))
        } else if let Some((object, rest)) = place.split_once('[') {
            let word = rest.strip_suffix(']').ok_or_else(bad)?;
            (object, StoreTarget::DictWord(number(word)?))
        } else {
            let (object, index) = place.split_once('#').ok_or_else(bad)?;
            (object, StoreTarget::Inline(number(index)?))
        };
        let entry = SnapEntry::store(IrRef(reference(object)?), target, IrRef(reference(value)?));
        out.push(if sunk {
            entry.with_flags(SnapEntry::SINK)
        } else {
            entry
        });
        return Ok(());
    }
    if let Some(marker) = text.strip_prefix("G:") {
        let parts: Vec<&str> = marker.split('/').collect();
        let (object, resume, image_top, ret_dst, flags) = match parts.as_slice() {
            [object, resume, image_top] => (object, resume, image_top, 0, 0),
            [object, resume, image_top, ret_dst, flags] => {
                (object, resume, image_top, number(ret_dst)?, number(flags)?)
            }
            _ => return Err(format!("bad generator marker `{text}`")),
        };
        out.push(SnapEntry::consumed_generator(
            IrRef(reference(object)?),
            ret_dst,
        ));
        out.push(SnapEntry(
            FrameData::new(number(resume)?, flags, number(image_top)?).0,
        ));
        return Ok(());
    }
    if let Some(frame) = text.strip_prefix('F') {
        let (slot, rest) = frame
            .split_once(':')
            .ok_or_else(|| format!("bad frame marker `{text}`"))?;
        let parts: Vec<&str> = rest.split('/').collect();
        let [function, ret_dst, resume, flags, nargs] = parts.as_slice() else {
            return Err(format!("bad frame marker `{text}`"));
        };
        out.push(SnapEntry::frame(
            number(slot)?,
            IrRef(reference(function)?),
            number(ret_dst)?,
        ));
        out.push(SnapEntry(
            FrameData::new(number(resume)?, number(flags)?, number(nargs)?).0,
        ));
        return Ok(());
    }
    let (slot, value) = text
        .split_once(':')
        .ok_or_else(|| format!("bad snapshot entry `{text}`"))?;
    let mut flags = 0;
    let mut value = value;
    loop {
        if let Some(rest) = value.strip_suffix('!') {
            flags |= SnapEntry::NORESTORE;
            value = rest;
        } else if let Some(rest) = value.strip_suffix('~') {
            flags |= SnapEntry::SINK;
            value = rest;
        } else {
            break;
        }
    }
    let slot: u32 = number(slot)?;
    if slot > SnapEntry::SLOT_MAX {
        return Err(format!("slot too large `{text}`"));
    }
    out.push(SnapEntry::new(slot, IrRef(reference(value)?), flags));
    Ok(())
}

/// `snap N ins nnnn pc P top T depth D flags F count C mcofs M [ entries ]`.
fn snap_line(buf: &mut IrBuf, tokens: &[&str]) -> Res<()> {
    let [
        n,
        "ins",
        ins,
        "pc",
        pc,
        "top",
        top,
        "depth",
        depth,
        "flags",
        flags,
        "count",
        count,
        "mcofs",
        mcofs,
        "[",
        rest @ ..,
    ] = tokens
    else {
        return Err("bad snapshot line".to_owned());
    };
    let (last, entry_tokens) = rest
        .split_last()
        .ok_or_else(|| "unterminated snapshot".to_owned())?;
    if *last != "]" {
        return Err("unterminated snapshot".to_owned());
    }
    let mut entries = Vec::new();
    for token in entry_tokens {
        entry(token, &mut entries)?;
    }
    let ins = reference(ins)?;
    if ins < REF_BIAS {
        return Err("snapshot must start at an instruction".to_owned());
    }
    let snap = SnapShot {
        ins: IrRef(ins),
        pc: number(pc)?,
        topslot: number(top)?,
        depth: number(depth)?,
        flags: number(flags)?,
        count: number(count)?,
        mcofs: number(mcofs)?,
        ..SnapShot::default()
    };
    let number_given: u32 = number(n)?;
    let pushed = buf
        .push_snapshot(snap, &entries)
        .map_err(|error| error.to_string())?;
    if pushed != number_given {
        return Err(format!(
            "snapshot {number_given} out of order (expected {pushed})"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::dump::dump;
    use crate::ir::ops::{SLOAD_INTS, SLOAD_TYPECHECK, conv_mode};

    /// A trace using every operand kind, constants of every opcode and both snapshot forms.
    fn sample() -> IrBuf {
        let mut buf = IrBuf::new(3, 10, 2, 5);
        let one = buf.kint(1).expect("room");
        let half = buf.kflt(0.5).expect("room");
        let obj = buf.kobj(IrType::FUNC, 0x1000).expect("room");
        let ptr = buf.kptr(0x2000).expect("room");
        let val = buf.kval(abi::Value::NONE.to_bits()).expect("room");
        let big = buf.ki64(-7).expect("room");
        let k = buf.k32(IrType::I32, (-3_i32) as u32).expect("room");
        let entries = [
            SnapEntry::new(0, IrRef::FIRST, SnapEntry::NORESTORE),
            SnapEntry::frame(4, obj, 1),
            SnapEntry(FrameData::new(12, 3, 2).0),
            SnapEntry::new(4, one, 0),
            SnapEntry::generator(obj),
            SnapEntry(FrameData::new(7, 0, 3).0),
            SnapEntry::new(2, one, 0),
        ];
        buf.snapshot(10, 9, 1, 0, &entries).expect("room");
        let s = buf
            .emit(
                IrOp::SLOAD,
                IrType::INT.guarded(),
                1,
                SLOAD_TYPECHECK | SLOAD_INTS,
            )
            .expect("room");
        let a = buf
            .emit(
                IrOp::ADDOV,
                IrType::INT.guarded().with(IrType::PHI),
                s.0,
                one.0,
            )
            .expect("room");
        let f = buf
            .emit(
                IrOp::CONV,
                IrType::FLT,
                a.0,
                conv_mode(IrType::INT, IrType::FLT),
            )
            .expect("room");
        buf.emit(IrOp::ADD, IrType::FLT, f.0, half.0).expect("room");
        buf.emit(IrOp::FPMATH, IrType::FLT, f.0, 3).expect("room");
        buf.emit(IrOp::FLOAD, IrType::U32, IrRef::TH.0, Field::ThPoll as u16)
            .expect("room");
        let arg = buf
            .emit(IrOp::CARG, IrType::NIL, ptr.0, val.0)
            .expect("room");
        buf.emit(IrOp::CALLS, IrType::VAL, arg.0, 4).expect("room");
        buf.emit(IrOp::CALLN, IrType::I64, 0, 1).expect("room");
        buf.emit(IrOp::ADD, IrType::I64, big.0, big.0)
            .expect("room");
        buf.emit(IrOp::BAND, IrType::I32, k.0, k.0).expect("room");
        buf.snapshot(11, 9, 0, crate::ir::SNAP_SYNC, &[])
            .expect("room");
        buf.emit(IrOp::LOOP, IrType::NIL.guarded(), 0, 0)
            .expect("room");
        buf
    }

    #[test]
    fn round_trip() {
        let buf = sample();
        let text = dump(&buf);
        let parsed = parse(&text).expect("parses");
        assert_eq!(parsed, buf);
        assert_eq!(dump(&parsed), text);
    }

    #[test]
    fn round_trip_assembled() {
        let mut buf = sample();
        buf.assembled = true;
        for r in buf.inst_refs() {
            buf.ins_mut(r).expect("ins").set_regsp(r.0 as u8 % 30, 2);
        }
        for r in buf.const_refs() {
            buf.ins_mut(r)
                .expect("ins")
                .set_regsp(crate::ir::RID_NONE, 0);
        }
        let text = dump(&buf);
        assert!(text.starts_with("trace 3 start 10 asm\n"));
        assert!(text.contains(" @128/0\n"));
        let parsed = parse(&text).expect("parses");
        assert_eq!(dump(&parsed), text);
        for r in buf.inst_refs() {
            assert_eq!(parsed.ins(r), buf.ins(r));
        }
    }

    #[test]
    fn round_trip_sink_tags() {
        let mut buf = sample();
        buf.sink_tags = true;
        for r in buf.inst_refs() {
            buf.ins_mut(r)
                .expect("ins")
                .set_regsp(crate::ir::RID_NONE, 0);
        }
        let text = dump(&buf);
        assert!(text.starts_with("trace 3 start 10 sink\n"));
        let parsed = parse(&text).expect("parses");
        assert!(parsed.sink_tags && !parsed.assembled);
        assert_eq!(dump(&parsed), text);
    }

    #[test]
    fn errors_name_the_line() {
        let text = "trace 1 start 0\nk K001 none KPRI\nk K003 false KPRI\n";
        let error = parse(text).expect_err("out of order");
        assert_eq!(error.line, 3);
        assert!(parse("").is_err());
        assert!(parse("trace 1 start 0\n0000 ptr NOSUCH\n").is_err());
        let error = parse("trace 1 start 0\n0005 ptr BASE #0 #0\n").expect_err("order");
        assert_eq!(error.line, 2);
    }

    #[test]
    fn calls_read_by_name_or_id() {
        const TRACE: &str = "trace 1 start 0\n0000 ptr BASE #0 #0\n0001 int CALLN 0000 call:";
        for (call, id) in [
            ("dict_get", 7),
            ("7", 7),
            ("7:dict_get", 7),
            ("9999:native", 9999),
        ] {
            let buf = parse(&format!("{TRACE}{call}\n"))
                .unwrap_or_else(|error| panic!("{call}: {error}"));
            assert_eq!(buf.ins(IrRef(REF_BIAS + 1)).op2, id, "`call:{call}`");
        }
        let error = parse(&format!("{TRACE}atan2\n")).expect_err("no static helper of that name");
        assert_eq!(
            error,
            ParseError {
                line: 3,
                message: "no helper named `atan2`".to_owned(),
            }
        );
    }

    #[test]
    fn comments_and_blank_lines() {
        let text = "# comment\n\ntrace 1 start 0\nk K001 none KPRI\n0000 ptr BASE #0 #0\n";
        let buf = parse(text).expect("parses");
        assert_eq!(buf.op(IrRef::BASE), IrOp::BASE);
        assert_eq!(buf.ty(IrRef::NONE), IrType::NONE);
    }
}
