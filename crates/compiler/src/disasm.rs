//! Canonical, role-driven bytecode listings for `x2 --dump=bc` and `x2 --dump=live`.
//!
//! The instruction listing is generic over [`Listing`], so the runtime's `_x2.dis` lists
//! loaded code objects with the same format.

mod repr;

use std::fmt::{self, Write};

use abi::{CmpFlags, CommonConst, Ins, Op, Operands, Role, SiteKind, Wide};

use crate::code::{CellSource, CodeFlags, CodeUnit, IterSite, PositionEntry};
use crate::live::live_sets;
use crate::opflags::{
    FORMAT_HAS_SPEC, IMPORT_EAGER, IMPORT_LAZY, IMPORT_LEVEL_SHIFT, IMPORT_MODE_MASK,
    JS_BINOP_K_LEFT, JS_BR_CMP_CONST, JS_BR_CMP_CONST_LEFT, JS_BR_CMP_MAX, JS_BR_CMP_SENSE_BIT,
    JS_BR_IF_TRUE, MAKE_CELL_KEEP, SUPER_JS, SUPER_TWO_ARGS, YIELD_DELEGATED,
};
use repr::ConstantRepr;
pub use repr::Text;

/// A code object whose instructions [`write_listing`] can print.
///
/// Implemented by [`CodeUnit`]; the runtime implements it for loaded code objects.
pub trait Listing {
    /// The canonical instruction words.
    fn words(&self) -> &[Ins];
    /// The position table, one entry per run of equal locations.
    fn positions(&self) -> &[PositionEntry];
    /// Writes the symbolic operand `index` of `role`: a `Role::Name`, a `Role::Cell` (as
    /// `U<i> name`) or an attribute or global site (as `@name`).
    fn write_symbol(&self, f: &mut fmt::Formatter<'_>, role: Role, index: usize) -> fmt::Result;
    /// Appends text to the line of the instruction starting at `pc` before its newline;
    /// `site` is the instruction's inline-cache site operand, if it has one.
    fn annotate(
        &self,
        out: &mut String,
        pc: usize,
        site: Option<(SiteKind, usize)>,
    ) -> fmt::Result {
        let _ = (out, pc, site);
        Ok(())
    }
}

impl Listing for CodeUnit {
    fn words(&self) -> &[Ins] {
        &self.code
    }

    fn positions(&self) -> &[PositionEntry] {
        &self.positions
    }

    fn write_symbol(&self, f: &mut fmt::Formatter<'_>, role: Role, index: usize) -> fmt::Result {
        match role {
            Role::Name => write!(f, "N'{}'", Text(&self.names[index])),
            Role::Cell => write!(f, "U{index} {}", Text(self.name(self.cells[index].name))),
            Role::Site(SiteKind::Attr) => write!(f, "@{}", Text(self.name(self.sites.attr[index]))),
            Role::Site(SiteKind::Global) => {
                write!(f, "@{}", Text(self.name(self.sites.global[index])))
            }
            _ => unreachable!("only names, cells and named sites are symbolic"),
        }
    }
}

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
    writeln!(
        out,
        "  flags={} argcount={} posonly={} kwonly={} nlocals={} framesize={}",
        code.flags, code.argcount, code.posonly, code.kwonly, code.nlocals, code.framesize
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
                CellSource::LazySlot(slot) => write!(out, "lazy slot r{slot}")?,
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
    write_listing(out, code)?;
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

/// Prints the live-register sets of a code unit and its children depth-first, for
/// `x2 --dump=live` (codegen.md §1.3.1).
///
/// Per unit: the header line of `--dump=bc`, `  nlocals=N framesize=M`, then one line per
/// instruction `  PC  OPNAME  {temporaries}` listing the temporaries live on entry (fixed
/// slots `r0 .. r(nlocals-1)` are always live and not repeated), then
/// `  loops: PC {temporaries}, ...` for the loop headers.
pub fn dump_live(code: &CodeUnit) -> String {
    let mut out = String::new();
    write_live_unit(&mut out, code).expect("writing to a String cannot fail");
    out
}

fn write_live_unit(out: &mut String, code: &CodeUnit) -> fmt::Result {
    writeln!(
        out,
        "code {} name={} file={} line={}",
        Text(&code.qualname),
        Text(&code.name),
        Text(&code.filename),
        code.first_line
    )?;
    writeln!(
        out,
        "  nlocals={} framesize={}",
        code.nlocals, code.framesize
    )?;
    let sets = live_sets(code).expect("emitted code has live sets");
    for index in 0..sets.len() {
        let pc = sets.pc(index) as usize;
        let word = if code.code[pc].op() == Some(Op::WIDE) {
            code.code[pc + 1]
        } else {
            code.code[pc]
        };
        let op = word.op().expect("live sets require valid bytecode");
        write!(out, "  {pc:5}  {:<24} ", op.name())?;
        write_temporaries(out, &sets, index)?;
        out.push('\n');
    }
    if !sets.loop_headers().is_empty() {
        out.push_str("  loops: ");
        for (i, &(pc, index)) in sets.loop_headers().iter().enumerate() {
            separator(out, i);
            write!(out, "{pc} ")?;
            write_temporaries(out, &sets, index)?;
        }
        out.push('\n');
    }
    for child in &code.children {
        out.push('\n');
        write_live_unit(out, child)?;
    }
    Ok(())
}

/// Writes the live temporaries of `index` as `{r4, r6-r9}`: runs of consecutive registers
/// collapse to `first-last`.
pub fn write_temporaries(
    out: &mut String,
    sets: &crate::live::LiveSets,
    index: usize,
) -> fmt::Result {
    out.push('{');
    let mut run: Option<(u32, u32)> = None;
    let mut first = true;
    let mut flush = |out: &mut String, (start, end): (u32, u32)| -> fmt::Result {
        if !first {
            out.push_str(", ");
        }
        first = false;
        if start == end {
            write!(out, "r{start}")
        } else {
            write!(out, "r{start}-r{end}")
        }
    };
    for reg in sets.registers(index).filter(|&reg| reg >= sets.nlocals()) {
        run = match run {
            Some((start, end)) if end + 1 == reg => Some((start, reg)),
            Some(previous) => {
                flush(out, previous)?;
                Some((reg, reg))
            }
            None => Some((reg, reg)),
        };
    }
    if let Some(last) = run {
        flush(out, last)?;
    }
    out.push('}');
    Ok(())
}

fn separator(out: &mut String, index: usize) {
    if index != 0 {
        out.push_str(", ");
    }
}

impl fmt::Display for CodeFlags {
    /// The set flags by name, `|`-separated (`0` when none), as `x2 --dump=bc` prints them.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut first = true;
        for (flag, name) in [
            (Self::OPTIMIZED, "OPTIMIZED"),
            (Self::NEWLOCALS, "NEWLOCALS"),
            (Self::VARARGS, "VARARGS"),
            (Self::VARKEYWORDS, "VARKEYWORDS"),
            (Self::NESTED, "NESTED"),
            (Self::GENERATOR, "GENERATOR"),
            (Self::COROUTINE, "COROUTINE"),
            (Self::ASYNC_GENERATOR, "ASYNC_GENERATOR"),
            (Self::FUTURE_ANNOTATIONS, "FUTURE_ANNOTATIONS"),
            (Self::HAS_DOCSTRING, "HAS_DOCSTRING"),
            (Self::METHOD, "METHOD"),
            (Self::JS, "JS"),
            (Self::JS_THIS, "JS_THIS"),
            (Self::JS_CONSTRUCTABLE, "JS_CONSTRUCTABLE"),
            (Self::JS_ARGUMENTS, "JS_ARGUMENTS"),
            (Self::JS_NEW_TARGET, "JS_NEW_TARGET"),
        ] {
            if self.contains(flag) {
                if !first {
                    f.write_char('|')?;
                }
                f.write_str(name)?;
                first = false;
            }
        }
        if first {
            f.write_char('0')?;
        }
        Ok(())
    }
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

/// Appends the instruction lines of `code` in the `x2 --dump=bc` format: one line per
/// instruction, `  PC LINE  OPNAME operands`, with jump targets resolved and `[wide]` marks.
pub fn write_listing<L: Listing + ?Sized>(out: &mut String, code: &L) -> fmt::Result {
    let words = code.words();
    let mut pc = 0;
    let mut positions = code.positions().iter().peekable();
    let mut line = 0;
    while pc < words.len() {
        while let Some(position) = positions.peek()
            && position.pc as usize <= pc
        {
            line = position.location.line;
            positions.next();
        }
        pc = write_instruction(out, code, pc, line)?;
    }
    Ok(())
}

/// Appends the [`write_listing`] line of the instruction starting at word `start` (source
/// line `line`, 0 for none) and returns the word after it.
///
/// The JIT's listings print the bytecode a trace or baseline code covers this way.
///
/// # Panics
/// When `start` is not the first word of a valid instruction.
pub fn write_instruction<L: Listing + ?Sized>(
    out: &mut String,
    code: &L,
    start: usize,
    line: u32,
) -> Result<usize, fmt::Error> {
    let words = code.words();
    let mut pc = start;
    let prefix = (words[pc].op() == Some(Op::WIDE)).then(|| words[pc]);
    pc += usize::from(prefix.is_some());
    let core = words[pc];
    let op = core.op().expect("disassembly requires valid bytecode");
    let wide = prefix.map(|prefix| Wide::new(prefix, core));
    pc += op.words();
    write!(out, "  {start:5} ")?;
    if line == 0 {
        write!(out, "{:>5}", "-")?;
    } else {
        write!(out, "{line:5}")?;
    }
    let c = wide.map_or_else(|| core.c(), Wide::c);
    let mnemonic = match op {
        Op::JS_BINOP_K if words[pc - 1].bits() & JS_BINOP_K_LEFT != 0 => "JS_BINOP_KV",
        Op::JS_BR_CMP if c as u32 & JS_BR_CMP_CONST != 0 => "JS_BR_CMP_K",
        _ => op.name(),
    };
    write!(out, "  {mnemonic}")?;
    let a = wide.map_or_else(|| core.a(), Wide::a);
    let mut first = true;
    let mut site = None;
    let mut field = |role, value| -> fmt::Result {
        if let Role::Site(kind) = role {
            site = Some((kind, value as usize));
        }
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
    match op.operands_for_c(c as u32) {
        Operands::Abc { a: ar, b: br, c: cr } => {
            let b = wide.map_or_else(|| core.b(), Wide::b);
            field(ar, a as i64)?;
            field(br, b as i64)?;
            field(cr, c as i64)?;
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
        let x = words[pc - 1];
        if let Role::Site(kind) = role {
            site = Some((kind, x.bits() as usize));
        }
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
    code.annotate(out, start, site)?;
    out.push('\n');
    Ok(pc)
}

struct OperandRepr<'a, L: ?Sized> {
    code: &'a L,
    op: Op,
    role: Role,
    value: i64,
    next: usize,
}

impl<L: Listing + ?Sized> fmt::Display for OperandRepr<'_, L> {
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
            Role::Name | Role::Cell | Role::Site(SiteKind::Attr | SiteKind::Global) => {
                code.write_symbol(f, role, index)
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
        Op::MAKE_CELL => f.write_str(match value {
            MAKE_CELL_KEEP => "KEEP",
            2 => "LAZY_EMPTY",
            3 => "LAZY_NEXT",
            _ => "0",
        }),
        Op::RESUME => f.write_str("START"),
        Op::YIELD => f.write_str(match value {
            YIELD_DELEGATED => "DELEGATED",
            crate::opflags::YIELD_JS_AWAIT => "JS_AWAIT",
            crate::opflags::YIELD_JS_AWAIT_NEXT => "JS_AWAIT_NEXT",
            crate::opflags::YIELD_JS_AWAIT_NEXT_ITEM => "JS_AWAIT_NEXT_ITEM",
            crate::opflags::YIELD_JS_AWAIT_CALL_ITEM => "JS_AWAIT_CALL_ITEM",
            _ => "VALUE",
        }),
        Op::RAISE => f.write_str(match value {
            0 => "0",
            1 => "EXC",
            3 => "EXC|CAUSE",
            5 => "EXC|JS",
            _ => unreachable!("valid raise flags"),
        }),
        Op::ASSERT_FAIL => f.write_str(if value == 0 { "0" } else { "NO_MESSAGE" }),
        Op::LOAD_SUPER_ATTR | Op::LOAD_SUPER_METHOD => {
            f.write_str(if value & SUPER_TWO_ARGS != 0 { "TWO_ARGS" } else { "ZERO_ARGS" })?;
            if value & SUPER_JS != 0 {
                f.write_str("|JS")?;
            }
            Ok(())
        }
        Op::LOAD_COMMON_CONST => write!(
            f,
            "{:?}",
            CommonConst::from_u8(value as u8).expect("valid common constant")
        ),
        Op::CMP_K | Op::BR_CMP_VV | Op::BR_CMP_VK => {
            let flags = CmpFlags::from_u8(value as u8).expect("valid comparison flags");
            f.write_str(flags.op().name())?;
            if op != Op::CMP_K {
                write!(f, "|{:?}", flags.sense())?;
            }
            if flags.constant_left() {
                f.write_str("|KLeft")?;
            }
            Ok(())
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
        Op::IMPORT_NAME => {
            let mode = match value & IMPORT_MODE_MASK {
                IMPORT_LAZY => "LAZY",
                IMPORT_EAGER => "EAGER",
                _ => "PLAIN",
            };
            write!(f, "level={}|{mode}", value >> IMPORT_LEVEL_SHIFT)
        }
        Op::JS_BINOP | Op::JS_BINOP_K => f.write_str(
            [
                "ADD",
                "SUB",
                "MUL",
                "DIV",
                "MOD",
                "POW",
                "BITAND",
                "BITOR",
                "BITXOR",
                "SHL",
                "SHR",
                "USHR",
                "SEQ",
                "SNE",
                "AEQ",
                "ANE",
                "LT",
                "LE",
                "GT",
                "GE",
                "IN",
                "INSTANCEOF",
                "PREPARE_KEY",
            ][(value & !JS_BINOP_K_LEFT) as usize],
        ),
        Op::JS_UNARY => f.write_str(
            [
                "POS", "NEG", "BITNOT", "NOT", "BOOL", "TYPEOF", "TOSTRING", "TONUMERIC", "INC",
                "DEC",
            ][value as usize],
        ),
        Op::JS_BR_TRUTHY => f.write_str(if value == JS_BR_IF_TRUE {
            "IF_TRUE"
        } else {
            "IF_FALSE"
        }),
        Op::JS_BR_CMP => write!(
            f,
            "{}|{}{}",
            ["SEQ", "SNE", "AEQ", "ANE", "LT", "LE", "GT", "GE"]
                [((value & JS_BR_CMP_MAX) >> 1) as usize],
            if value & JS_BR_CMP_SENSE_BIT == 0 {
                "IfFalse"
            } else {
                "IfTrue"
            },
            if value & JS_BR_CMP_CONST_LEFT == 0 { "" } else { "|KLeft" }
        ),
        _ => unreachable!("flag formatting covers every flag-bearing opcode"),
    }
}
