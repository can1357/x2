//! Canonical, role-driven bytecode listings for `x2 --dump=bc` and `x2 --dump=live`.
//!
//! The instruction listing is generic over [`Listing`], so the runtime's `_x2.dis` lists
//! loaded code objects with the same format.

mod parse;
mod repr;

use std::fmt::{self, Write};

use abi::{CmpFlags, CommonConst, Ins, Op, Operands, Role, SiteKind, Wide};
use fast_hash::FastSet;

use crate::code::{
    CellSource, CodeFlags, CodeUnit, Constant, IterSite, MembershipRegion, NameIdx, PositionEntry,
};
use crate::live::{LiveSets, live_sets};
use crate::opflags::{
    FORMAT_HAS_SPEC, IMPORT_EAGER, IMPORT_LAZY, IMPORT_LEVEL_SHIFT, IMPORT_MODE_MASK,
    JS_BINOP_K_LEFT, JS_BR_CMP_CONST, JS_BR_CMP_CONST_LEFT, JS_BR_CMP_MAX, JS_BR_CMP_SENSE_BIT,
    JS_BR_IF_TRUE, MAKE_CELL_KEEP, SUPER_JS, SUPER_TWO_ARGS, YIELD_DELEGATED,
};
use repr::ConstantRepr;
pub use parse::{ParseError, listing_line, parse, parse_instruction, parse_instruction_at};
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
    /// `U<i> name`) or an attribute or global site (as `@name`). Ambiguous symbols carry
    /// an `@index` suffix.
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
            Role::Name => {
                let name = self.name(NameIdx::new(index as u32));
                let ambiguous = self.names.iter().filter(|text| text.as_ref() == name).nth(1).is_some();
                write_name_operand(f, name, index, ambiguous)
            }
            Role::Cell => write!(f, "U{index} {}", Text(self.name(self.cells[index].name))),
            Role::Site(SiteKind::Attr | SiteKind::Global) => {
                let sites = site_names(self, role);
                let name = self.name(sites[index]);
                let ambiguous = sites.iter().filter(|&&id| self.name(id) == name).nth(1).is_some();
                write_site_operand(f, name, index, ambiguous)
            }
            _ => unreachable!("only names, cells and named sites are symbolic"),
        }
    }
}

fn site_names(code: &CodeUnit, role: Role) -> &[NameIdx] {
    match role {
        Role::Site(SiteKind::Attr) => &code.sites.attr,
        Role::Site(SiteKind::Global) => &code.sites.global,
        _ => unreachable!("expected a named site role"),
    }
}

fn duplicates<'a>(names: impl IntoIterator<Item = &'a str>) -> FastSet<&'a str> {
    let mut seen = FastSet::default();
    let mut repeated = FastSet::default();
    for name in names {
        if !seen.insert(name) {
            repeated.insert(name);
        }
    }
    repeated
}

/// Formats the symbolic spelling of a name operand; adds its index only when ambiguous.
pub fn write_name_operand(
    f: &mut fmt::Formatter<'_>,
    name: &str,
    index: usize,
    ambiguous: bool,
) -> fmt::Result {
    write!(f, "N'{}'", Text(name))?;
    if ambiguous {
        write!(f, "@{index}")?;
    }
    Ok(())
}

/// Formats a named cache site; adds its index only when several sites share the spelling.
pub fn write_site_operand(
    f: &mut fmt::Formatter<'_>,
    name: &str,
    index: usize,
    ambiguous: bool,
) -> fmt::Result {
    write!(f, "@{}", Text(name))?;
    if ambiguous {
        write!(f, "@{index}")?;
    }
    Ok(())
}

/// Canonical instruction symbols indexed once per block, rather than searched per operand.
struct UnitListing<'a, L: ?Sized> {
    code: &'a CodeUnit,
    listing: &'a L,
    repeated_names: FastSet<&'a str>,
    repeated_attr: FastSet<&'a str>,
    repeated_global: FastSet<&'a str>,
}

impl<L: Listing + ?Sized> Listing for UnitListing<'_, L> {
    fn words(&self) -> &[Ins] {
        &self.code.code
    }

    fn positions(&self) -> &[PositionEntry] {
        &self.code.positions
    }

    fn annotate(&self, out: &mut String, pc: usize, site: Option<(SiteKind, usize)>) -> fmt::Result {
        self.listing.annotate(out, pc, site)
    }

    fn write_symbol(&self, f: &mut fmt::Formatter<'_>, role: Role, index: usize) -> fmt::Result {
        match role {
            Role::Name => {
                let name = &*self.code.names[index];
                write_name_operand(f, name, index, self.repeated_names.contains(name))
            }
            Role::Site(kind @ (SiteKind::Attr | SiteKind::Global)) => {
                let name = self.code.name(site_names(self.code, role)[index]);
                let repeated = if kind == SiteKind::Attr { &self.repeated_attr } else { &self.repeated_global };
                write_site_operand(f, name, index, repeated.contains(name))
            }
            _ => self.code.write_symbol(f, role, index),
        }
    }
}

fn write_descriptor(
    out: &mut String,
    code: &CodeUnit,
    repeated: &FastSet<&str>,
    index: NameIdx,
) -> fmt::Result {
    let name = code.name(index);
    write!(out, "{}", Text(name))?;
    if name.is_empty() || repeated.contains(name) {
        write!(out, "@{}", index.raw())?;
    }
    Ok(())
}

/// Prints a code unit and its children depth-first in the canonical bytecode dump format.
pub fn disassemble(code: &CodeUnit) -> String {
    let mut out = String::new();
    write_unit(&mut out, code).expect("writing to a String cannot fail");
    out
}

fn write_unit(out: &mut String, code: &CodeUnit) -> fmt::Result {
    write_block(out, code, code)?;
    for child in &code.children {
        out.push('\n');
        write_unit(out, child)?;
    }
    Ok(())
}

/// Appends one code block without its children, optionally annotating its instructions
/// through a live [`Listing`] of the same code.
pub fn write_block<L: Listing + ?Sized>(
    out: &mut String,
    code: &CodeUnit,
    listing: &L,
) -> fmt::Result {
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
    let repeated_names = duplicates(code.names.iter().map(AsRef::as_ref));
    if !code.slot_names.is_empty() {
        out.push_str("  slots: ");
        for (i, &name) in code.slot_names.iter().enumerate() {
            separator(out, i);
            write!(out, "r{i} ")?;
            write_descriptor(out, code, &repeated_names, name)?;
        }
        out.push('\n');
    }
    if !code.virtual_tuples.is_empty() {
        out.push_str("  virtual_tuples: ");
        for (i, tuple) in code.virtual_tuples.iter().enumerate() {
            separator(out, i);
            write!(out, "r{} r{} {}", tuple.slot, tuple.first, tuple.len)?;
        }
        out.push('\n');
    }
    write_membership(out, &code.membership)?;
    if !code.cells.is_empty() {
        out.push_str("  cells: ");
        for (i, cell) in code.cells.iter().enumerate() {
            separator(out, i);
            write!(out, "U{i} ")?;
            write_descriptor(out, code, &repeated_names, cell.name)?;
            out.push(' ');
            if cell.constant {
                out.push_str("const ");
            }
            match cell.source {
                CellSource::Slot(slot) => write!(out, "slot r{slot}")?,
                CellSource::LazySlot(slot) => write!(out, "lazy slot r{slot}")?,
                CellSource::Closure(index) => write!(out, "closure {index}")?,
                CellSource::Value(index) => write!(out, "value closure {index}")?,
            }
        }
        out.push('\n');
    }
    if !code.consts.is_empty() {
        out.push_str("  consts:\n");
        for (i, constant) in code.consts.iter().enumerate() {
            write!(out, "    K{i} = {}", ConstantRepr { code, constant })?;
            match constant {
                Constant::Tuple(items)
                | Constant::FrozenSet(items)
                | Constant::DictShape(items)
                | Constant::Template(items) => {
                    write_refs(out, items.iter().map(|index| index.raw()), 'K')?;
                }
                Constant::Slice { start, stop, step } => {
                    write_refs(out, [start.raw(), stop.raw(), step.raw()], 'K')?;
                }
                Constant::KwNames(names) => {
                    write_refs(out, names.iter().map(|index| index.raw()), 'N')?;
                }
                Constant::ClassPattern(pattern) => {
                    write_refs(out, pattern.keywords.iter().map(|index| index.raw()), 'N')?;
                }
                Constant::Code(index) => write!(out, " [child {index}]")?,
                _ => {}
            }
            out.push('\n');
        }
    }
    write_sites(out, code, &repeated_names)?;
    if !code.names.is_empty() {
        out.push_str("  names: ");
        for (i, name) in code.names.iter().enumerate() {
            separator(out, i);
            write!(out, "'{}'", Text(name))?;
        }
        out.push('\n');
    }
    if !code.children.is_empty() {
        writeln!(out, "  children: {}", code.children.len())?;
    }
    if let Some(index) = code.docstring {
        writeln!(out, "  docstring: K{}", index.raw())?;
    }
    if !code.positions.is_empty() {
        out.push_str("  positions: ");
        for (i, PositionEntry { pc, location }) in code.positions.iter().enumerate() {
            separator(out, i);
            write!(
                out,
                "{pc}:{}:{}:{}:{}",
                location.line, location.end_line, location.col, location.end_col
            )?;
        }
        out.push('\n');
    }
    if !code.live_tops.is_empty() {
        out.push_str("  live_tops: ");
        for (i, top) in code.live_tops.iter().enumerate() {
            separator(out, i);
            write!(out, "{top}")?;
        }
        out.push('\n');
    }
    out.push_str("  code:\n");
    write_listing(out, &UnitListing {
        code,
        listing,
        repeated_names,
        repeated_attr: duplicates(code.sites.attr.iter().map(|&id| code.name(id))),
        repeated_global: duplicates(code.sites.global.iter().map(|&id| code.name(id))),
    })?;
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
    Ok(())
}

// Repr is for reading; the suffix keeps the original table entries even if two slots
// have the same repr and value.
fn write_refs(
    out: &mut String,
    items: impl IntoIterator<Item = u32>,
    prefix: char,
) -> fmt::Result {
    out.push_str(" [refs");
    for index in items {
        write!(out, " {prefix}{index}")?;
    }
    out.push(']');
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
    match live_sets(code) {
        Some(sets) => write_live_rows(out, code, &sets)?,
        // Past the analysis budget (`MAX_SET_WORDS`).
        None => out.push_str("  (no live sets)\n"),
    }
    for child in &code.children {
        out.push('\n');
        write_live_unit(out, child)?;
    }
    Ok(())
}

/// The rows and loop headers of `sets`, the live sets of `code`.
fn write_live_rows(out: &mut String, code: &CodeUnit, sets: &LiveSets) -> fmt::Result {
    for index in 0..sets.len() {
        let pc = sets.pc(index) as usize;
        let word = code.code[pc + code.code[pc].prefix_words()];
        let op = word.op().expect("live sets require valid bytecode");
        write!(out, "  {pc:5}  {:<24} ", op.name())?;
        write_temporaries(out, sets, index)?;
        out.push('\n');
    }
    if !sets.loop_headers().is_empty() {
        out.push_str("  loops: ");
        for (i, &(pc, index)) in sets.loop_headers().iter().enumerate() {
            separator(out, i);
            write!(out, "{pc} ")?;
            write_temporaries(out, sets, index)?;
        }
        out.push('\n');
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

/// The `membership:` header line of a listing, when `regions` has any: each region as
/// `START..END ITEMS in|not_in`, a condition's followed by `if_true TARGET` or
/// `if_false TARGET` (codegen.md §2.2.3).
pub fn write_membership(out: &mut String, regions: &[MembershipRegion]) -> fmt::Result {
    if regions.is_empty() {
        return Ok(());
    }
    out.push_str("  membership: ");
    for (i, region) in regions.iter().enumerate() {
        separator(out, i);
        let test = if region.negated { "not_in" } else { "in" };
        write!(out, "{}..{} {} {test}", region.start, region.end, region.items)?;
        if let Some(jump) = region.jump {
            let sense = if jump.if_true { "if_true" } else { "if_false" };
            write!(out, " {sense} {}", jump.target)?;
        }
    }
    out.push('\n');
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
        let mut remaining = self.bits();
        for (flag, name) in CODE_FLAGS {
            if self.contains(flag) {
                if !first {
                    f.write_char('|')?;
                }
                f.write_str(name)?;
                remaining &= !flag.bits();
                first = false;
            }
        }
        if remaining != 0 {
            if !first {
                f.write_char('|')?;
            }
            return write!(f, "{remaining:#x}");
        }
        if first {
            f.write_char('0')?;
        }
        Ok(())
    }
}

const CODE_FLAGS: [(CodeFlags, &str); 20] = [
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
    (CodeFlags::JS, "JS"),
    (CodeFlags::JS_THIS, "JS_THIS"),
    (CodeFlags::JS_CONSTRUCTABLE, "JS_CONSTRUCTABLE"),
    (CodeFlags::JS_ARGUMENTS, "JS_ARGUMENTS"),
    (CodeFlags::JS_ARGC, "JS_ARGC"),
    (CodeFlags::JS_NEW_TARGET, "JS_NEW_TARGET"),
    (CodeFlags::JS_LIVE_LOCALS, "JS_LIVE_LOCALS"),
    (CodeFlags::JS_FUNCTION_METADATA, "JS_FUNCTION_METADATA"),
    (CodeFlags::JS_COMMONJS, "JS_COMMONJS"),
];

fn write_sites(out: &mut String, code: &CodeUnit, repeated: &FastSet<&str>) -> fmt::Result {
    out.push_str("  sites: attr ");
    for (i, &name) in code.sites.attr.iter().enumerate() {
        separator(out, i);
        write_descriptor(out, code, repeated, name)?;
    }
    out.push_str("; global ");
    for (i, &name) in code.sites.global.iter().enumerate() {
        separator(out, i);
        write_descriptor(out, code, repeated, name)?;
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
    if !code.sites.fields.is_empty() {
        out.push_str("; field ");
        for (i, site) in code.sites.fields.iter().enumerate() {
            separator(out, i);
            write!(out, "{site}")?;
        }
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
    let (core, wide, prefix) = Wide::split(&words[start..]).expect("valid instruction");
    let op = core.op().expect("disassembly requires valid bytecode");
    let pc = start + prefix + op.words();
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
    match prefix {
        1 => out.push_str(" [wide]"),
        2 => out.push_str(" [wide32]"),
        _ => {}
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

const JS_BINOPS: &[&str] = &[
    "ADD", "SUB", "MUL", "DIV", "MOD", "POW", "BITAND", "BITOR", "BITXOR", "SHL", "SHR",
    "USHR", "SEQ", "SNE", "AEQ", "ANE", "LT", "LE", "GT", "GE", "IN", "INSTANCEOF", "PREPARE_KEY",
];
const JS_UNARY_OPS: &[&str] = &[
    "POS", "NEG", "BITNOT", "NOT", "BOOL", "TYPEOF", "TOSTRING", "TONUMERIC", "INC", "DEC",
    "SLOPPY_THIS",
];
const JS_COMPARISONS: &[&str] = &["SEQ", "SNE", "AEQ", "ANE", "LT", "LE", "GT", "GE"];

fn write_flag(f: &mut fmt::Formatter<'_>, op: Op, value: u32) -> fmt::Result {
    match op.canonical() {
        Op::LOAD_BOOL | Op::RERAISE | Op::TRY_COUNT_RANGE_BIT => write!(f, "{value}"),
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
        Op::JS_BINOP | Op::JS_BINOP_K => {
            f.write_str(JS_BINOPS[(value & !JS_BINOP_K_LEFT) as usize])
        }
        Op::JS_UNARY => f.write_str(JS_UNARY_OPS[value as usize]),
        Op::JS_BR_TRUTHY => f.write_str(if value == JS_BR_IF_TRUE {
            "IF_TRUE"
        } else {
            "IF_FALSE"
        }),
        Op::JS_BR_CMP => write!(
            f,
            "{}|{}{}",
            JS_COMPARISONS[((value & JS_BR_CMP_MAX) >> 1) as usize],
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
