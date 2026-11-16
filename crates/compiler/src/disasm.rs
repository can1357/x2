//! Canonical, role-driven bytecode listings for `x2 --dump=bc`.

mod repr;

use std::fmt::{self, Write};

use abi::{CmpFlags, CommonConst, Op, Operands, Role, SiteKind, Wide};

use crate::code::{CellSource, CodeFlags, CodeUnit, IterSite};
use crate::opflags::{FORMAT_HAS_SPEC, MAKE_CELL_KEEP, YIELD_DELEGATED};
use repr::{ConstantRepr, Text};

/// Prints a code unit and its children depth-first in the canonical bytecode dump format.
pub fn disassemble(code: &CodeUnit) -> String {
    let mut out = String::new();
    write_unit(&mut out, code).expect("writing to a String cannot fail");
    out
}

fn write_unit(out: &mut String, code: &CodeUnit) -> fmt::Result {
    writeln!(
        out,
        "code {} name={} file={} line={}",
        Text(&code.qualname),
        Text(&code.name),
        Text(&code.filename),
        code.first_line
    )?;
    out.push_str("  flags=");
    write_flags(out, code.flags)?;
    writeln!(
        out,
        " argcount={} posonly={} kwonly={} nlocals={} framesize={}",
        code.argcount, code.posonly, code.kwonly, code.nlocals, code.framesize
    )?;
    if !code.slot_names.is_empty() {
        out.push_str("  slots: ");
        for (i, &name) in code.slot_names.iter().enumerate() {
            separator(out, i);
            write!(out, "r{i} {}", Text(code.name(name)))?;
        }
        out.push('\n');
    }
    if !code.cells.is_empty() {
        out.push_str("  cells: ");
        for (i, cell) in code.cells.iter().enumerate() {
            separator(out, i);
            write!(out, "U{i} {} ", Text(code.name(cell.name)))?;
            match cell.source {
                CellSource::Slot(slot) => write!(out, "slot r{slot}")?,
                CellSource::Closure(index) => write!(out, "closure {index}")?,
            }
        }
        out.push('\n');
    }
    if !code.consts.is_empty() {
        out.push_str("  consts:\n");
        for (i, constant) in code.consts.iter().enumerate() {
            writeln!(out, "    K{i} = {}", ConstantRepr { code, constant })?;
        }
    }
    write_sites(out, code)?;
    out.push_str("  code:\n");
    write_instructions(out, code)?;
    if !code.exceptions.is_empty() {
        out.push_str("  exceptions:\n");
        for entry in &code.exceptions {
            writeln!(
                out,
                "    [{}, {}) -> {} exc r{}",
                entry.start, entry.end, entry.target, entry.exc_dst
            )?;
        }
    }
    if !code.loops.is_empty() {
        out.push_str("  loops: ");
        for (i, pc) in code.loops.iter().enumerate() {
            separator(out, i);
            write!(out, "{pc}")?;
        }
        out.push('\n');
    }
    for child in &code.children {
        out.push('\n');
        write_unit(out, child)?;
    }
    Ok(())
}

fn separator(out: &mut String, index: usize) {
    if index != 0 {
        out.push_str(", ");
    }
}

fn write_flags(out: &mut String, flags: CodeFlags) -> fmt::Result {
    let mut first = true;
    for (flag, name) in [
        (CodeFlags::OPTIMIZED, "OPTIMIZED"),
        (CodeFlags::NEWLOCALS, "NEWLOCALS"),
        (CodeFlags::VARARGS, "VARARGS"),
        (CodeFlags::VARKEYWORDS, "VARKEYWORDS"),
        (CodeFlags::NESTED, "NESTED"),
        (CodeFlags::GENERATOR, "GENERATOR"),
        (CodeFlags::COROUTINE, "COROUTINE"),
        (CodeFlags::ASYNC_GENERATOR, "ASYNC_GENERATOR"),
        (CodeFlags::FUTURE_ANNOTATIONS, "FUTURE_ANNOTATIONS"),
        (CodeFlags::HAS_DOCSTRING, "HAS_DOCSTRING"),
        (CodeFlags::METHOD, "METHOD"),
    ] {
        if flags.contains(flag) {
            if !first {
                out.push('|');
            }
            out.push_str(name);
            first = false;
        }
    }
    if first {
        out.write_char('0')?;
    }
    Ok(())
}

fn write_sites(out: &mut String, code: &CodeUnit) -> fmt::Result {
    out.push_str("  sites: attr ");
    for (i, &name) in code.sites.attr.iter().enumerate() {
        separator(out, i);
        write!(out, "{}", Text(code.name(name)))?;
    }
    out.push_str("; global ");
    for (i, &name) in code.sites.global.iter().enumerate() {
        separator(out, i);
        write!(out, "{}", Text(code.name(name)))?;
    }
    out.push_str("; call ");
    for (i, site) in code.sites.call.iter().enumerate() {
        separator(out, i);
        write!(out, "C{i}")?;
        if let Some(kw) = site.kwnames {
            write!(out, " kw=K{}", kw.raw())?;
        }
    }
    write!(out, "; item {}; iter ", code.sites.item)?;
    for (i, site) in code.sites.iter.iter().enumerate() {
        separator(out, i);
        let purpose = match site {
            IterSite::For => "for",
            IterSite::AsyncFor => "async-for",
            IterSite::YieldFrom => "yield-from",
        };
        write!(out, "T{i} {purpose}")?;
    }
    out.push('\n');
    Ok(())
}

fn write_instructions(out: &mut String, code: &CodeUnit) -> fmt::Result {
    let mut pc = 0;
    let mut positions = code.positions.iter().peekable();
    let mut line = 0;
    while pc < code.code.len() {
        let start = pc;
        while let Some(position) = positions.peek()
            && position.pc as usize <= start
        {
            line = position.location.line;
            positions.next();
        }
        let prefix = (code.code[pc].op() == Some(Op::WIDE)).then(|| code.code[pc]);
        pc += usize::from(prefix.is_some());
        let core = code.code[pc];
        let op = core.op().expect("disassembly requires valid bytecode");
        let wide = prefix.map(|prefix| Wide::new(prefix, core));
        pc += op.words();
        write!(out, "  {start:5} ")?;
        if line == 0 {
            write!(out, "{:>5}", "-")?;
        } else {
            write!(out, "{line:5}")?;
        }
        write!(out, "  {}", op.name())?;
        let a = wide.map_or_else(|| core.a(), Wide::a);
        let mut first = true;
        let mut field = |role, value| -> fmt::Result {
            if role != Role::Unused {
                out.push_str(if first { " " } else { ", " });
                first = false;
                write!(
                    out,
                    "{}",
                    OperandRepr {
                        code,
                        op,
                        role,
                        value,
                        next: pc
                    }
                )?;
            }
            Ok(())
        };
        match op.info().operands {
            Operands::Abc { a: ar, b, c } => {
                field(ar, a as i64)?;
                field(b, wide.map_or_else(|| core.b(), Wide::b) as i64)?;
                field(c, wide.map_or_else(|| core.c(), Wide::c) as i64)?;
            }
            Operands::Ad { a: ar, d } => {
                field(ar, a as i64)?;
                let value = if d.is_signed() {
                    wide.map_or_else(|| core.sd(), Wide::sd) as i64
                } else {
                    wide.map_or_else(|| core.d(), Wide::d) as i64
                };
                field(d, value)?;
            }
        }
        if let Some(role) = op.info().x {
            let x = code.code[pc - 1];
            let value = if role.is_signed() {
                x.x_displacement() as i64
            } else {
                i64::from(x.bits())
            };
            out.push_str(match role {
                Role::Jump => ", ",
                Role::Site(SiteKind::Call | SiteKind::Item | SiteKind::Iter) => " +",
                _ => " +X ",
            });
            write!(
                out,
                "{}",
                OperandRepr {
                    code,
                    op,
                    role,
                    value,
                    next: pc
                }
            )?;
        }
        if wide.is_some() {
            out.push_str(" [wide]");
        }
        out.push('\n');
    }
    Ok(())
}

struct OperandRepr<'a> {
    code: &'a CodeUnit,
    op: Op,
    role: Role,
    value: i64,
    next: usize,
}

impl fmt::Display for OperandRepr<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            code,
            op,
            role,
            value,
            next,
        } = *self;
        let index = value as usize;
        match role {
            Role::Unused => Ok(()),
            Role::High => unreachable!("WIDE is decoded with its core"),
            Role::Reg(_) | Role::Window(..) => write!(f, "r{value}"),
            Role::Const => write!(f, "K{value}"),
            Role::Name => write!(f, "N'{}'", Text(&code.names[index])),
            Role::Cell => write!(f, "U{value} {}", Text(code.name(code.cells[index].name))),
            Role::Site(SiteKind::Attr) => write!(f, "@{}", Text(code.name(code.sites.attr[index]))),
            Role::Site(SiteKind::Global) => {
                write!(f, "@{}", Text(code.name(code.sites.global[index])))
            }
            Role::Site(SiteKind::Call) => write!(f, "C{value}"),
            Role::Site(SiteKind::Item) => write!(f, "I{value}"),
            Role::Site(SiteKind::Iter) => write!(f, "T{value}"),
            Role::Imm => write!(f, "{value}"),
            Role::Count => write!(f, "#{value}"),
            Role::Jump => write!(f, "-> {}", next as i64 + value),
            Role::Flags => write_flag(f, op, value as u32),
        }
    }
}

fn write_flag(f: &mut fmt::Formatter<'_>, op: Op, value: u32) -> fmt::Result {
    match op.canonical() {
        Op::LOAD_BOOL | Op::RERAISE => write!(f, "{value}"),
        Op::MAKE_CELL => f.write_str(if value == MAKE_CELL_KEEP { "KEEP" } else { "0" }),
        Op::RESUME => f.write_str("START"),
        Op::YIELD => f.write_str(if value == YIELD_DELEGATED {
            "DELEGATED"
        } else {
            "VALUE"
        }),
        Op::RAISE => f.write_str(match value {
            0 => "0",
            1 => "EXC",
            3 => "EXC|CAUSE",
            _ => unreachable!("valid raise flags"),
        }),
        Op::ASSERT_FAIL => f.write_str(if value == 0 { "0" } else { "NO_MESSAGE" }),
        Op::LOAD_COMMON_CONST => write!(
            f,
            "{:?}",
            CommonConst::from_u8(value as u8).expect("valid common constant")
        ),
        Op::BR_CMP_VV | Op::BR_CMP_VK => {
            let flags = CmpFlags::from_u8(value as u8).expect("valid comparison flags");
            write!(f, "{}|{:?}", flags.op().name(), flags.sense())
        }
        Op::FORMAT_VALUE | Op::BUILD_INTERPOLATION => {
            f.write_str(match value & 3 {
                0 => "NONE",
                1 => "STR",
                2 => "REPR",
                3 => "ASCII",
                _ => unreachable!(),
            })?;
            if value & FORMAT_HAS_SPEC != 0 {
                f.write_str("|HAS_SPEC")?;
            }
            Ok(())
        }
        _ => unreachable!("flag formatting covers every flag-bearing opcode"),
    }
}
