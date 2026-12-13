//! The inverse of the canonical bytecode listing. Structural and semantic verification is
//! separate (`crate::verify`).

use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt;
use std::str::FromStr;

use abi::{BranchSense, CmpFlags, CmpOp, CommonConst, Ins, Op, Operands, Role, SiteKind};
use frontend::ast::{Ast, PyString};

use super::CODE_FLAGS;
use crate::code::{
    CallSite, CellDesc, CellSource, ClassPattern, CodeFlags, CodeUnit, ConstIdx, Constant,
    EnvSpec, ExceptionEntry, FunctionInputs, FunctionSpec, Int, Intrinsic, IterSite, Location, NameIdx,
    MembershipJump, MembershipRegion, PositionEntry, Sites, VirtualTuple,
};
use crate::opflags::*;

/// A listing that does not parse.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseError {
    /// The 1-based input line.
    pub line: usize,
    /// What is wrong with the input.
    pub message: String,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}: {}", self.line, self.message)
    }
}

impl std::error::Error for ParseError {}

#[derive(Clone, Copy)]
struct Line<'a> {
    number: usize,
    text: &'a str,
}

type Result<T, E = ParseError> = std::result::Result<T, E>;

impl<'a> Line<'a> {
    fn error(self, message: impl Into<String>) -> ParseError {
        ParseError { line: self.number, message: message.into() }
    }

    fn split(self, text: &'a str, separator: &str) -> Result<(&'a str, &'a str)> {
        text.split_once(separator)
            .ok_or_else(|| self.error(format!("expected {separator:?}")))
    }

    fn strip(self, text: &'a str, prefix: &str) -> Result<&'a str> {
        text.strip_prefix(prefix)
            .ok_or_else(|| self.error(format!("expected {prefix:?}")))
    }

    fn number<T: FromStr>(self, text: &str) -> Result<T> {
        text.trim().parse().map_err(|_| self.error(format!("invalid number {text:?}")))
    }

    fn index(self, text: &'a str, prefix: &str) -> Result<u32> {
        self.number(self.strip(text, prefix)?)
    }

    fn entry(self, text: &'a str, prefix: &str, expected: usize) -> Result<&'a str> {
        let (index, tail) = word(text);
        if self.index(index, prefix)? as usize != expected {
            return Err(self.error(format!("expected {prefix}{expected}")));
        }
        Ok(tail)
    }
}

fn lines(text: &str) -> impl Iterator<Item = Line<'_>> {
    text.lines().enumerate().filter_map(|(index, text)| {
        (!text.trim().is_empty()).then_some(Line { number: index + 1, text })
    })
}

fn word(text: &str) -> (&str, &str) {
    text.split_once(char::is_whitespace)
        .map_or((text, ""), |(head, tail)| (head, tail.trim_start()))
}

fn list(text: &str) -> impl Iterator<Item = &str> {
    text.split(", ").filter(|_| !text.is_empty())
}

/// Reads a `--dump=bc` listing, including its nested blocks in depth-first order.
pub fn parse(text: &str) -> std::result::Result<CodeUnit, ParseError> {
    let mut input = lines(text).peekable();
    let mut pending: Vec<Block<'_>> = Vec::new();
    let mut body = Vec::new();
    while let Some(header) = input.next() {
        body.clear();
        while input.peek().is_some_and(|line| !line.text.starts_with("code ")) {
            if let Some(line) = input.next() {
                body.push(line);
            }
        }
        let mut block = parse_block(header, &body)?;
        loop {
            if block.unit.children.len() < block.child_count {
                pending.push(block);
                break;
            }
            for (line, name, index) in block.code_refs {
                if block.unit.children.get(index as usize).is_none_or(|child| child.qualname.as_ref() != name.as_ref()) {
                    return Err(line.error(format!("child {index} does not name {name:?}")));
                }
            }
            let Some(mut parent) = pending.pop() else {
                if let Some(next) = input.peek() {
                    return Err(next.error("unexpected additional code block"));
                }
                return Ok(block.unit);
            };
            parent.unit.children.push(block.unit);
            block = parent;
        }
    }
    Err(Line { number: text.lines().count().max(1), text: "" }.error(if pending.is_empty() {
        "expected a code block"
    } else {
        "missing nested code block"
    }))
}

/// Finds the 1-based listing line of an instruction or code header for a verifier diagnostic.
/// If no header matches, returns the first line; if only the PC is missing, returns the header.
pub fn listing_line(text: &str, qualname: &str, pc: Option<u32>) -> usize {
    let mut header = None;
    let mut matching = false;
    for line in lines(text) {
        if line.text.starts_with("code ") {
            matching = header_fields(line).is_ok_and(|(name, _, _, _)| &*name == qualname);
            if matching {
                let first = *header.get_or_insert(line.number);
                if pc.is_none() {
                    return first;
                }
            }
        } else if matching && instruction_line(line).is_ok_and(|(offset, _, _)| Some(offset) == pc) {
            return line.number;
        }
    }
    header.unwrap_or(1)
}

struct Block<'a> {
    unit: CodeUnit,
    child_count: usize,
    code_refs: Vec<(Line<'a>, Box<str>, u32)>,
}

/// A code header's qualified name, name, file and first line.
type HeaderFields<'a> = (Cow<'a, str>, Cow<'a, str>, Cow<'a, str>, u32);

fn header_fields(line: Line<'_>) -> Result<HeaderFields<'_>> {
    let (qualname, rest) = line.split(line.strip(line.text, "code ")?, " name=")?;
    let (name, rest) = line.split(rest, " file=")?;
    let (file, first) = line.split(rest, " line=")?;
    Ok((metadata(line, qualname)?, metadata(line, name)?, metadata(line, file)?, line.number(first)?))
}

fn parse_block<'a>(header: Line<'a>, body: &[Line<'a>]) -> Result<Block<'a>> {
    let (qualname, name, filename, first_line) = header_fields(header)?;
    let Some((&frame, fields)) = body.split_first() else {
        return Err(header.error("missing frame description"));
    };
    let mut operands = frame.text.split_whitespace();
    let mut next = |prefix| {
        operands.next().and_then(|token| token.strip_prefix(prefix))
            .ok_or_else(|| frame.error(format!("expected {prefix}")))
    };
    let flags = CodeFlags::from_bits_retain(parse_bits(frame, next("flags=")?, CODE_FLAGS.map(|(flag, name)| (name, flag.bits())))?);
    let argcount = frame.number(next("argcount=")?)?;
    let posonly = frame.number(next("posonly=")?)?;
    let kwonly = frame.number(next("kwonly=")?)?;
    let nlocals = frame.number(next("nlocals=")?)?;
    let framesize = frame.number(next("framesize=")?)?;
    if operands.next().is_some() {
        return Err(frame.error("extra frame fields"));
    }
    let mut unit = CodeUnit {
        name: name.into_owned().into_boxed_str(),
        qualname: qualname.into_owned().into_boxed_str(),
        filename: filename.into_owned().into_boxed_str(),
        first_line, flags, argcount, posonly, kwonly, nlocals, framesize,
        code: Vec::new(), consts: Vec::new(), children: Vec::new(), names: Vec::new(),
        slot_names: Vec::new(), virtual_tuples: Vec::new(), membership: Vec::new(), cells: Vec::new(), sites: Sites::default(),
        exceptions: Vec::new(),
        positions: Vec::new(), loops: Vec::new(), docstring: None, live_tops: Vec::new(),
    };
    let mut child_count = None;
    let mut slots = None;
    let mut virtual_tuples = None;
    let mut membership = None;
    let mut cells = None;
    let mut sites = None;
    let mut consts = None;
    let mut names = None;
    let mut positions = None;
    let mut live_tops = None;
    let mut docstring = None;
    let mut cursor = 0;
    while let Some(&line) = fields.get(cursor) {
        let text = line.text.trim_start();
        cursor += 1;
        match text {
            "code:" => break,
            "consts:" => {
                if consts.is_some() {
                    return Err(line.error("duplicate consts section"));
                }
                let start = cursor;
                while fields.get(cursor).is_some_and(|line| line.text.trim_start().starts_with('K')) {
                    cursor += 1;
                }
                consts = Some(&fields[start..cursor]);
            }
            _ => {
                let (key, value) = line.split(text, ":")?;
                let value = value.strip_prefix(' ').unwrap_or(value);
                let field = match key {
                    "slots" => &mut slots,
                    "virtual_tuples" => &mut virtual_tuples,
                    "membership" => &mut membership,
                    "cells" => &mut cells,
                    "sites" => &mut sites,
                    "names" => &mut names,
                    "positions" => &mut positions,
                    "live_tops" => &mut live_tops,
                    "children" => &mut child_count,
                    "docstring" => &mut docstring,
                    _ => return Err(line.error(format!("unknown section {key:?}"))),
                };
                if field.replace((line, value)).is_some() {
                    return Err(line.error(format!("duplicate {key} section")));
                }
            }
        }
    }
    if cursor == 0 || fields[cursor - 1].text.trim_start() != "code:" {
        return Err(header.error("missing code section"));
    }
    if let Some((line, text)) = names {
        unit.names = list(text).map(|name| quoted_metadata(line, name)).collect::<Result<_>>()?;
    }
    let names = symbol_indices(unit.names.iter().map(|name| Some(name.as_ref())));
    if let Some((line, text)) = slots {
        for (i, entry) in list(text).enumerate() {
            unit.slot_names.push(name_index(line, &unit.names, line.entry(entry, "r", i)?, Some(&names))?);
        }
    }
    if let Some((line, text)) = virtual_tuples {
        for entry in list(text) {
            let (slot, rest) = word(entry);
            let (first, len) = word(rest);
            unit.virtual_tuples.push(VirtualTuple {
                slot: line.index(slot, "r")?,
                first: line.index(first, "r")?,
                len: line.number(len)?,
            });
        }
    }
    if let Some((line, text)) = membership {
        for entry in list(text) {
            let (range, rest) = word(entry);
            let (start, end) = line.split(range, "..")?;
            let (items, rest) = word(rest);
            let (test, rest) = word(rest);
            let negated = match test {
                "in" => false,
                "not_in" => true,
                _ => return Err(line.error(format!("invalid membership test {test:?}"))),
            };
            let jump = if rest.is_empty() {
                None
            } else {
                let (sense, target) = word(rest);
                let if_true = match sense {
                    "if_true" => true,
                    "if_false" => false,
                    _ => return Err(line.error(format!("invalid membership jump {sense:?}"))),
                };
                Some(MembershipJump { if_true, target: line.number(target)? })
            };
            unit.membership.push(MembershipRegion {
                start: line.number(start)?,
                end: line.number(end)?,
                items: line.number(items)?,
                negated,
                jump,
            });
        }
    }
    if let Some((line, text)) = cells {
        for (i, entry) in list(text).enumerate() {
            let entry = line.entry(entry, "U", i)?;
            let (source, operand) = entry.rsplit_once(' ').ok_or_else(|| line.error("expected a cell source"))?;
            let (name, value) = if let Some(name) = source.strip_suffix(" lazy slot") {
                (name, CellSource::LazySlot(line.index(operand, "r")?))
            } else if let Some(name) = source.strip_suffix(" slot") {
                (name, CellSource::Slot(line.index(operand, "r")?))
            } else if let Some(name) = source.strip_suffix(" value closure") {
                (name, CellSource::Value(line.number(operand)?))
            } else if let Some(name) = source.strip_suffix(" closure") {
                (name, CellSource::Closure(line.number(operand)?))
            } else {
                return Err(line.error("unknown cell source"));
            };
            let (name, constant) = name.strip_suffix(" const").map_or((name, false), |name| (name, true));
            unit.cells.push(CellDesc { name: name_index(line, &unit.names, name, Some(&names))?, source: value, constant });
        }
    }
    if let Some((line, text)) = sites {
        unit.sites = parse_sites(line, text, &unit.names, &names)?;
    }
    if let Some((line, text)) = positions {
        for row in list(text) {
            let mut fields = row.split(':');
            let mut next = || line.number(fields.next().ok_or_else(|| line.error("short position entry"))?);
            let pc = next()?;
            let location = Location { line: next()?, end_line: next()?, col: next()?, end_col: next()? };
            if fields.next().is_some() {
                return Err(line.error("extra position fields"));
            }
            unit.positions.push(PositionEntry { pc, location });
        }
    }
    if let Some((line, text)) = live_tops {
        unit.live_tops = list(text).map(|value| line.number(value)).collect::<Result<_>>()?;
    }
    if let Some((line, text)) = docstring {
        unit.docstring = Some(ConstIdx::new(line.index(text, "K")?));
    }
    let mut code_refs = Vec::new();
    for &line in consts.unwrap_or_default() {
        let (index, text) = line.split(line.text.trim_start(), " = ")?;
        if line.index(index, "K")? as usize != unit.consts.len() {
            return Err(line.error(format!("expected K{}", unit.consts.len())));
        }
        let value = if let Some(rest) = text.strip_prefix("<code ") {
            let (qualname, index) = if let Some((name, index)) = rest.rsplit_once("> [child ") {
                let index = index.strip_suffix(']').ok_or_else(|| line.error("expected closing ]"))?;
                (name, line.number(index)?)
            } else {
                let name = rest.strip_suffix('>').ok_or_else(|| line.error("expected closing >"))?;
                (name, code_refs.len() as u32)
            };
            code_refs.push((line, metadata(line, qualname)?.into_owned().into_boxed_str(), index));
            Constant::Code(index)
        } else {
            parse_constant(line, text, &unit, 0)?
        };
        unit.consts.push(value);
    }
    let child_count = child_count.map_or(Ok(code_refs.len()), |(line, count)| line.number(count))?;
    let symbols = Symbols {
        names,
        attr: symbol_indices(site_symbols(&unit.names, &unit.sites.attr)),
        global: symbol_indices(site_symbols(&unit.names, &unit.sites.global)),
    };
    let mut source_line = 0;
    let mut exceptions = false;
    let mut loops = false;
    for &line in &fields[cursor..] {
        let text = line.text.trim_start();
        if let Some(entries) = text.strip_prefix("loops:") {
            if loops {
                return Err(line.error("duplicate loops section"));
            }
            loops = true;
            unit.loops = list(entries.trim_start()).map(|pc| line.number(pc)).collect::<Result<_>>()?;
        } else if text == "exceptions:" && !exceptions && !loops {
            exceptions = true;
        } else if loops {
            return Err(line.error("unexpected line after loops"));
        } else if exceptions {
            unit.exceptions.push(parse_exception(line, text)?);
        } else {
            let (pc, listed_line, instruction) = instruction_line(line)?;
            if pc as usize != unit.code.len() {
                return Err(line.error(format!("expected instruction at pc {}", unit.code.len())));
            }
            if positions.is_none() && listed_line != source_line {
                source_line = listed_line;
                unit.positions.push(PositionEntry { pc, location: Location::line(source_line) });
            }
            let instruction = instruction_words(&unit, pc, Line { text: instruction, ..line }, Some(&symbols))?;
            unit.code.extend_from_slice(instruction.words());
        }
    }
    drop(symbols);
    Ok(Block { unit, child_count, code_refs })
}

fn instruction_line(line: Line<'_>) -> Result<(u32, u32, &str)> {
    let (pc, rest) = word(line.text.trim_start());
    let (source, instruction) = word(rest);
    let source = if source == "-" { 0 } else { line.number(source)? };
    Ok((line.number(pc)?, source, instruction))
}

fn parse_exception(line: Line<'_>, text: &str) -> Result<ExceptionEntry> {
    let (start, tail) = line.split(line.strip(text, "[")?, ",")?;
    let (end, tail) = line.split(tail, ") -> ")?;
    let (target, reg) = line.split(tail, " exc r")?;
    Ok(ExceptionEntry {
        start: line.number(start)?, end: line.number(end)?, target: line.number(target)?, exc_dst: line.number(reg)?,
    })
}

fn parse_sites(line: Line<'_>, text: &str, names: &[Box<str>], indices: &SymbolIndices<'_>) -> Result<Sites> {
    let (attr, tail) = line.split(line.strip(text, "attr ")?, "; global ")?;
    let (global, tail) = line.split(tail, "; call ")?;
    let (call, tail) = line.split(tail, "; item ")?;
    let (item, iter) = line.split(tail, "; iter")?;
    let iter = iter.strip_prefix(' ').unwrap_or(iter);
    let (iter, fields) = iter.split_once("; field ").unwrap_or((iter, ""));
    let mut out = Sites {
        attr: list(attr).map(|name| name_index(line, names, name, Some(indices))).collect::<Result<_>>()?,
        global: list(global).map(|name| name_index(line, names, name, Some(indices))).collect::<Result<_>>()?,
        item: line.number(item)?,
        ..Sites::default()
    };
    for (i, entry) in list(call).enumerate() {
        let tail = line.entry(entry, "C", i)?;
        let kwnames = (!tail.is_empty()).then(|| line.index(tail, "kw=K").map(ConstIdx::new)).transpose()?;
        out.call.push(CallSite { kwnames });
    }
    for (i, entry) in list(iter).enumerate() {
        out.iter.push(match line.entry(entry, "T", i)? {
            "for" => IterSite::For,
            "async-for" => IterSite::AsyncFor,
            "yield-from" => IterSite::YieldFrom,
            _ => return Err(line.error("unknown iterator purpose")),
        });
    }
    for entry in list(fields) {
        out.fields.push(line.number(entry)?);
    }
    Ok(out)
}

fn metadata<'a>(line: Line<'_>, text: &'a str) -> Result<Cow<'a, str>> {
    if !text.contains('\\') {
        return Ok(Cow::Borrowed(text));
    }
    let value = unescape(line, text, None)?;
    value.as_py_str().as_str().map(|text| Cow::Owned(text.to_owned()))
        .ok_or_else(|| line.error("metadata contains a surrogate"))
}

fn quoted_metadata(line: Line<'_>, text: &str) -> Result<Box<str>> {
    if !text.contains('\\')
        && let Some(quote @ ('\'' | '"')) = text.chars().next()
        && let Some(body) = text[1..].strip_suffix(quote)
        && !body.contains(quote)
    {
        return Ok(body.into());
    }
    let value = quoted(line, text)?;
    value.as_py_str().as_str().map(Into::into).ok_or_else(|| line.error("name contains a surrogate"))
}

type SymbolIndices<'a> = HashMap<&'a str, Option<u32>>;

struct Symbols<'a> {
    names: SymbolIndices<'a>,
    attr: SymbolIndices<'a>,
    global: SymbolIndices<'a>,
}

fn symbol_indices<'a>(names: impl Iterator<Item = Option<&'a str>>) -> SymbolIndices<'a> {
    let mut indices = HashMap::new();
    for (index, name) in names.enumerate() {
        if let Some(name) = name {
            indices.entry(name).and_modify(|index| *index = None).or_insert(Some(index as u32));
        }
    }
    indices
}

fn site_symbols<'a>(
    names: &'a [Box<str>],
    sites: &'a [NameIdx],
) -> impl Iterator<Item = Option<&'a str>> {
    sites.iter().map(move |id| names.get(id.index()).map(AsRef::as_ref))
}

fn selected_index<'a>(
    line: Line<'_>,
    wanted: &str,
    index: Option<u32>,
    at: impl FnOnce(usize) -> Option<&'a str>,
    names: impl Iterator<Item = Option<&'a str>>,
    indices: Option<&SymbolIndices<'_>>,
) -> Result<u32> {
    if let Some(index) = index {
        if at(index as usize) == Some(wanted) {
            return Ok(index);
        }
        return Err(line.error(format!("index {index} does not name {wanted:?}")));
    }
    let unknown = || line.error(format!("unknown name {wanted:?}"));
    let ambiguous = || line.error(format!("ambiguous name {wanted:?}; add an @index suffix"));
    if let Some(indices) = indices {
        return (*indices.get(wanted).ok_or_else(unknown)?).ok_or_else(ambiguous);
    }
    let mut matches = names.enumerate().filter(|(_, name)| *name == Some(wanted));
    let (index, _) = matches.next().ok_or_else(unknown)?;
    if matches.next().is_some() {
        return Err(ambiguous());
    }
    Ok(index as u32)
}

fn symbol_suffix<'a>(line: Line<'_>, text: &'a str) -> Result<(&'a str, Option<u32>)> {
    text.rsplit_once('@').map_or(Ok((text, None)), |(name, index)| {
        Ok((name, Some(line.number(index)?)))
    })
}

fn name_index(line: Line<'_>, names: &[Box<str>], text: &str, indices: Option<&SymbolIndices<'_>>) -> Result<NameIdx> {
    let (name, index) = symbol_suffix(line, text)?;
    name_operand(line, names, name, index, indices).map(NameIdx::new)
}

fn name_operand(
    line: Line<'_>,
    names: &[Box<str>],
    name: &str,
    index: Option<u32>,
    indices: Option<&SymbolIndices<'_>>,
) -> Result<u32> {
    let wanted = metadata(line, name)?;
    selected_index(
        line, &wanted, index, |index| names.get(index).map(AsRef::as_ref),
        names.iter().map(|name| Some(name.as_ref())), indices,
    )
}

/// Parses one canonical instruction as printed, without its line and PC columns. Absolute
/// jump targets are interpreted with the instruction starting at PC zero.
pub fn parse_instruction(unit: &CodeUnit, text: &str) -> std::result::Result<Vec<Ins>, ParseError> {
    parse_instruction_at(unit, 0, text)
}

/// Parses a canonical instruction whose absolute jump targets are relative to its location
/// at `pc`. Use this when replacing one instruction of an existing code object.
pub fn parse_instruction_at(unit: &CodeUnit, pc: u32, text: &str) -> std::result::Result<Vec<Ins>, ParseError> {
    Ok(instruction_words(unit, pc, Line { number: 1, text: text.trim() }, None)?.words().to_vec())
}

struct Encoded {
    words: [Ins; 4],
    len: usize,
}

impl Encoded {
    const fn new() -> Self {
        Self { words: [Ins::x(0); 4], len: 0 }
    }

    fn extend<const N: usize>(&mut self, words: [Ins; N]) {
        self.words[self.len..self.len + N].copy_from_slice(&words);
        self.len += N;
    }

    fn push(&mut self, word: Ins) {
        self.extend([word]);
    }

    fn words(&self) -> &[Ins] {
        &self.words[..self.len]
    }
}

fn instruction_words(unit: &CodeUnit, pc: u32, line: Line<'_>, symbols: Option<&Symbols<'_>>) -> Result<Encoded> {
    let text = line.text.split_once("  | ").map_or(line.text, |(code, _)| code).trim_end();
    let (text, marked) = if let Some(core) = text.strip_suffix(" [wide32]") {
        (core, 2)
    } else if let Some(core) = text.strip_suffix(" [wide]") {
        (core, 1)
    } else {
        (text, 0)
    };
    let (mnemonic, args) = word(text);
    let (op, side) = match mnemonic {
        "JS_BINOP_KV" => (Op::JS_BINOP_K, JS_BINOP_K_LEFT),
        "JS_BR_CMP_K" => (Op::JS_BR_CMP, JS_BR_CMP_CONST),
        _ => (Op::from_name(mnemonic).ok_or_else(|| line.error(format!("unknown opcode {mnemonic:?}")))?, 0),
    };
    if matches!(op, Op::WIDE | Op::WIDE32) || op.is_quickened() {
        return Err(line.error("expected a canonical core opcode"));
    }
    let info = op.info();
    let (args, x) = match info.x {
        None => (args, 0),
        Some(role) => {
            let (core, extra) = if role == Role::Jump {
                args.rsplit_once(',').unwrap_or(("", args))
            } else {
                let (core, extra) = args.rsplit_once(" +").or_else(|| args.strip_prefix('+').map(|extra| ("", extra)))
                    .ok_or_else(|| line.error("missing X operand"))?;
                let extra = match role {
                    Role::Site(SiteKind::Call | SiteKind::Item | SiteKind::Iter) => extra,
                    _ => line.strip(extra, "X ")?,
                };
                (core, extra)
            };
            let mut value = operand(unit, op, role, extra.trim(), line, symbols)?;
            if op == Op::JS_BINOP_K {
                value |= i64::from(side);
            }
            (core, value)
        }
    };
    let roles = op.operands_for_c(if op == Op::JS_BR_CMP { side } else { 0 });
    let mut operands = args.split(',').map(str::trim).filter(|_| !args.is_empty());
    let mut read = |role| {
        if role == Role::Unused {
            Ok(0)
        } else {
            let text = operands.next().ok_or_else(|| line.error(format!("missing {role:?} operand")))?;
            operand(unit, op, role, text, line, symbols)
        }
    };
    let core_words = i64::try_from(op.words()).expect("constant opcode length");
    let next = |prefix| i64::from(pc) + core_words + prefix;
    let fits = |value, max| (0..=max).contains(&value);
    let range_error = || line.error("operand does not fit its instruction field");
    let mut result = Encoded::new();
    let prefix = match roles {
        Operands::Abc { a, b, c } => {
            let av = read(a)?;
            let bv = read(b)?;
            let mut cv = read(c)?;
            if op == Op::JS_BR_CMP {
                cv |= i64::from(side);
                if cv & i64::from(JS_BR_CMP_CONST_LEFT) != 0 && side == 0 {
                    return Err(line.error("KLeft requires JS_BR_CMP_K"));
                }
            }
            let byte = i64::from(u8::MAX);
            let half = i64::from(u16::MAX);
            let full = i64::from(u32::MAX);
            let wide32 = !fits(bv, half) || !fits(cv, half);
            let narrow = fits(av, byte) && fits(bv, byte) && fits(cv, byte);
            let prefix = if marked != 0 { marked } else if wide32 { 2 } else { i64::from(!narrow) };
            if !fits(av, half) || !fits(bv, full) || !fits(cv, full) {
                return Err(range_error());
            }
            match prefix {
                0 => result.push(Ins::abc(op, av as u8, bv as u8, cv as u8)),
                1 if !wide32 => result.extend(Ins::wide_abc(op, av as u16, bv as u16, cv as u16)),
                2 if wide32 && (fits(bv, half) || b.is_table_index()) && (fits(cv, half) || c.is_table_index()) => {
                    result.extend(Ins::wide32_abc(op, av as u16, bv as u32, cv as u32));
                }
                _ => return Err(range_error()),
            }
            prefix
        }
        Operands::Ad { a, d } => {
            let a = read(a)?;
            let value = read(d)?;
            let at = |prefix| if d == Role::Jump { value - next(prefix) } else { value };
            let narrow = if d.is_signed() { i16::try_from(at(0)).is_ok() } else { u16::try_from(at(0)).is_ok() };
            let prefix = if marked != 0 { marked } else { i64::from(!fits(a, i64::from(u8::MAX)) || !narrow) };
            let value = at(prefix);
            match (prefix, d.is_signed()) {
                (0, true) => result.push(Ins::aj(op, a as u8, value as i16)),
                (0, false) => result.push(Ins::ad(op, a as u8, value as u16)),
                (1, true) => result.extend(Ins::wide_aj(op, u16::try_from(a).map_err(|_| range_error())?, i32::try_from(value).map_err(|_| range_error())?)),
                (1, false) => result.extend(Ins::wide_ad(op, u16::try_from(a).map_err(|_| range_error())?, u32::try_from(value).map_err(|_| range_error())?)),
                _ => return Err(range_error()),
            }
            prefix
        }
    };
    if operands.next().is_some() {
        return Err(line.error("extra core operands"));
    }
    if let Some(role) = info.x {
        if role.is_signed() {
            let value = if role == Role::Jump { x - next(prefix) } else { x };
            result.push(Ins::x_jump(i32::try_from(value).map_err(|_| range_error())?));
        } else {
            result.push(Ins::x(u32::try_from(x).map_err(|_| range_error())?));
        }
    }
    Ok(result)
}

fn operand(unit: &CodeUnit, op: Op, role: Role, text: &str, line: Line<'_>, symbols: Option<&Symbols<'_>>) -> Result<i64> {
    let checked = |index: u32, length: usize| {
        if (index as usize) < length {
            Ok(i64::from(index))
        } else {
            Err(line.error(format!("{role:?} operand {index} is outside its table")))
        }
    };
    match role {
        Role::High | Role::Unused => Err(line.error("unexpected operand role")),
        Role::Reg(_) | Role::Window(..) => line.index(text, "r").map(i64::from),
        Role::Const => checked(line.index(text, "K")?, unit.consts.len()),
        Role::Name => {
            let text = line.strip(text, "N")?;
            if let Some(text) = text.strip_prefix('\'') {
                let (name, suffix) = line.split(text, "'")?;
                let index = (!suffix.is_empty()).then(|| line.index(suffix, "@")).transpose()?;
                name_operand(line, &unit.names, name, index, symbols.map(|symbols| &symbols.names)).map(i64::from)
            } else {
                checked(line.number(text)?, unit.names.len())
            }
        }
        Role::Cell => {
            let (index, name) = word(text);
            let index = line.index(index, "U")?;
            let value = checked(index, unit.cells.len())?;
            if !name.is_empty() {
                let wanted = metadata(line, name)?;
                let actual = unit.names.get(unit.cells[index as usize].name.index());
                if actual.is_none_or(|actual| **actual != *wanted) {
                    return Err(line.error(format!("cell U{index} does not name {wanted:?}")));
                }
            }
            Ok(value)
        }
        Role::Site(kind @ (SiteKind::Attr | SiteKind::Global)) => {
            let (sites, indices) = if kind == SiteKind::Attr {
                (&unit.sites.attr, symbols.map(|symbols| &symbols.attr))
            } else {
                (&unit.sites.global, symbols.map(|symbols| &symbols.global))
            };
            let (name, index) = symbol_suffix(line, line.strip(text, "@")?)?;
            let wanted = metadata(line, name)?;
            selected_index(
                line, &wanted, index,
                |index| sites.get(index).and_then(|id| unit.names.get(id.index())).map(AsRef::as_ref),
                site_symbols(&unit.names, sites), indices,
            ).map(i64::from)
        }
        Role::Site(SiteKind::Call) => checked(line.index(text, "C")?, unit.sites.call.len()),
        Role::Site(SiteKind::Item) => checked(line.index(text, "I")?, unit.sites.item as usize),
        Role::Site(SiteKind::Iter) => checked(line.index(text, "T")?, unit.sites.iter.len()),
        Role::Imm => line.number::<i32>(text).map(i64::from),
        Role::Count => line.index(text, "#").map(i64::from),
        Role::Jump => line.index(text, "->").map(i64::from),
        Role::Flags => parse_flags(line, op, text).map(i64::from),
    }
}

fn parse_bits<const N: usize>(line: Line<'_>, text: &str, names: [(&str, u32); N]) -> Result<u32> {
    let mut bits = 0;
    for part in text.split('|') {
        bits |= if part == "0" {
            0
        } else if let Some(hex) = part.strip_prefix("0x") {
            u32::from_str_radix(hex, 16).map_err(|_| line.error("invalid flag bits"))?
        } else {
            names.iter().find(|(name, _)| *name == part).map(|&(_, bit)| bit)
                .ok_or_else(|| line.error(format!("unknown flag {part:?}")))?
        };
    }
    Ok(bits)
}

fn parse_flags(line: Line<'_>, op: Op, text: &str) -> Result<u32> {
    let bad = || line.error(format!("invalid {} flags {text:?}", op.name()));
    let select = |names: &[&str], value| names.iter().position(|name| *name == value).map(|i| i as u32).ok_or_else(bad);
    let (value, k_left) = text.strip_suffix("|KLeft").map_or((text, false), |value| (value, true));
    match op {
        Op::LOAD_BOOL | Op::RERAISE | Op::TRY_COUNT_RANGE_BIT => line.number(text),
        Op::MAKE_CELL => select(&["0", "KEEP", "LAZY_EMPTY", "LAZY_NEXT"], text),
        Op::RESUME if text == "START" => Ok(0),
        Op::YIELD => select(&["VALUE", "DELEGATED", "JS_AWAIT", "JS_AWAIT_NEXT", "JS_AWAIT_NEXT_ITEM", "JS_AWAIT_CALL_ITEM"], text),
        Op::RAISE => match text { "0" => Ok(0), "EXC" => Ok(1), "EXC|CAUSE" => Ok(3), "EXC|JS" => Ok(5), _ => Err(bad()) },
        Op::ASSERT_FAIL => select(&["0", "NO_MESSAGE"], text),
        Op::LOAD_SUPER_ATTR | Op::LOAD_SUPER_METHOD => {
            let (value, js) = text.strip_suffix("|JS").map_or((text, 0), |value| (value, SUPER_JS));
            Ok(select(&["ZERO_ARGS", "TWO_ARGS"], value)? | js)
        }
        Op::LOAD_COMMON_CONST => (0..=u8::MAX).map_while(CommonConst::from_u8)
            .find(|value| format!("{value:?}") == text).map(|value| value as u32).ok_or_else(bad),
        Op::CMP_K | Op::BR_CMP_VV | Op::BR_CMP_VK => {
            let (name, sense) = if op == Op::CMP_K { (value, BranchSense::IfTrue) } else {
                let (name, sense) = value.split_once('|').ok_or_else(bad)?;
                let sense = match sense { "IfTrue" => BranchSense::IfTrue, "IfFalse" => BranchSense::IfFalse, _ => return Err(bad()) };
                (name, sense)
            };
            let flags = CmpFlags::new(CmpOp::from_name(name).ok_or_else(bad)?, sense);
            Ok(u32::from(if k_left { flags.with_constant_left() } else { flags }.to_u8()))
        }
        Op::FORMAT_VALUE | Op::BUILD_INTERPOLATION => {
            let (value, spec) = text.strip_suffix("|HAS_SPEC").map_or((text, 0), |value| (value, FORMAT_HAS_SPEC));
            Ok(select(&["NONE", "STR", "REPR", "ASCII"], value)? | spec)
        }
        Op::IMPORT_NAME => {
            let (level, mode) = line.split(line.strip(text, "level=")?, "|")?;
            let level: u32 = line.number(level)?;
            if level > u32::MAX >> IMPORT_LEVEL_SHIFT { return Err(bad()); }
            Ok((level << IMPORT_LEVEL_SHIFT) | select(&["PLAIN", "LAZY", "EAGER"], mode)?)
        }
        Op::JS_BINOP | Op::JS_BINOP_K => select(super::JS_BINOPS, text),
        Op::JS_UNARY => select(super::JS_UNARY_OPS, text),
        Op::JS_BR_TRUTHY => select(&["IF_FALSE", "IF_TRUE"], text),
        Op::JS_BR_CMP => {
            let (name, sense) = value.split_once('|').ok_or_else(bad)?;
            let condition = select(super::JS_COMPARISONS, name)?;
            Ok((condition << 1) | select(&["IfFalse", "IfTrue"], sense)? | if k_left { JS_BR_CMP_CONST_LEFT } else { 0 })
        }
        _ => Err(bad()),
    }
}

fn quoted(line: Line<'_>, value: &str) -> Result<PyString> {
    if !value.starts_with(['\'', '"']) || value.len() < 2 {
        return Err(line.error("expected a quoted literal"));
    }
    let quote = char::from(value.as_bytes()[0]);
    let body = value[1..].strip_suffix(quote).ok_or_else(|| line.error("missing closing quote"))?;
    unescape(line, body, Some(quote))
}

fn unescape(line: Line<'_>, text: &str, quote: Option<char>) -> Result<PyString> {
    let mut chars = text.chars();
    let mut out = PyString::with_capacity(text.len());
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            if Some(ch) == quote {
                return Err(line.error("unescaped quote"));
            }
            out.push(ch);
            continue;
        }
        let point = match chars.next() {
            Some('a') => 7, Some('b') => 8, Some('t') => 9, Some('n') => 10,
            Some('v') => 11, Some('f') => 12, Some('r') => 13,
            Some(ch @ ('\\' | '\'' | '"')) => u32::from(ch),
            Some(ch @ ('x' | 'u' | 'U')) => {
                let width = match ch { 'x' => 2, 'u' => 4, _ => 8 };
                let mut point = 0;
                for _ in 0..width {
                    let digit = chars.next().and_then(|ch| ch.to_digit(16)).ok_or_else(|| line.error("invalid hexadecimal escape"))?;
                    point = (point << 4) | digit;
                }
                if point > 0x10ffff { return Err(line.error("code point exceeds U+10FFFF")); }
                point
            }
            _ => return Err(line.error("invalid escape")),
        };
        out.push_code_point(point);
    }
    Ok(out)
}

/// Splits a comma-delimited literal form without splitting a quoted or nested value.
fn literal_items<'a>(line: Line<'a>, text: &'a str) -> Result<Vec<&'a str>> {
    let mut closing = Vec::new();
    let mut quote = None;
    let mut escaped = false;
    let mut items = Vec::new();
    let mut start = 0;
    for (i, ch) in text.char_indices() {
        if let Some(active) = quote {
            if escaped { escaped = false; }
            else if ch == '\\' { escaped = true; }
            else if ch == active { quote = None; }
        } else {
            match ch {
                '\'' | '"' => quote = Some(ch),
                '(' => closing.push(')'),
                '[' => closing.push(']'),
                '{' => closing.push('}'),
                ')' | ']' | '}' if closing.pop() != Some(ch) => return Err(line.error("unbalanced constant delimiters")),
                ',' if closing.is_empty() => {
                    let item = text[start..i].trim();
                    if item.is_empty() { return Err(line.error("missing constant item")); }
                    items.push(item);
                    start = i + 1;
                }
                _ => {}
            }
        }
    }
    if quote.is_some() || !closing.is_empty() { return Err(line.error("unterminated constant item")); }
    let last = text[start..].trim();
    if !last.is_empty() { items.push(last); }
    Ok(items)
}

fn indexes<'a>(line: Line<'a>, refs: &'a str, prefix: &str, length: usize) -> Result<Vec<u32>> {
    refs.split_whitespace().map(|item| {
        let index = line.index(item, prefix)?;
        if (index as usize) < length { Ok(index) }
        else { Err(line.error(format!("{item} must reference an existing entry"))) }
    }).collect()
}

fn parse_constant(line: Line<'_>, text: &str, unit: &CodeUnit, depth: usize) -> Result<Constant> {
    if depth >= 128 {
        return Err(line.error("literal is nested too deeply; use pool references"));
    }
    let (text, refs) = if let Some((value, refs)) = text.rsplit_once(" [refs")
        && let Some(refs) = refs.strip_suffix(']')
        && (refs.is_empty() || refs.starts_with(' '))
    { (value, Some(refs)) } else { (text, None) };
    let wrap = |open, close| text.strip_prefix(open).and_then(|text| text.strip_suffix(close));
    let constant_refs = |body| -> Result<Box<[ConstIdx]>> {
        let items = literal_items(line, body)?;
        if let Some(refs) = refs {
            let refs = indexes(line, refs, "K", unit.consts.len())?;
            if refs.len() != items.len() { return Err(line.error("constant reference count differs from its items")); }
            return Ok(refs.into_iter().map(ConstIdx::new).collect());
        }
        items.into_iter().map(|item| {
            if item.starts_with('K') {
                let index = line.index(item, "K")?;
                if (index as usize) < unit.consts.len() { return Ok(ConstIdx::new(index)); }
            } else {
                let value = parse_constant(line, item, unit, depth + 1)?;
                if let Some(index) = unit.consts.iter().position(|earlier| *earlier == value) {
                    return Ok(ConstIdx::new(index as u32));
                }
            }
            Err(line.error(format!("{item:?} must reference an earlier constant")))
        }).collect()
    };
    let name_refs = |body| -> Result<Box<[NameIdx]>> {
        let items = literal_items(line, body)?;
        if let Some(refs) = refs {
            let refs = indexes(line, refs, "N", unit.names.len())?;
            if refs.len() != items.len() { return Err(line.error("name reference count differs from its items")); }
            return Ok(refs.into_iter().map(NameIdx::new).collect());
        }
        items.into_iter().map(|item| {
            let name = quoted_metadata(line, item)?;
            unit.names.iter().position(|n| *n == name).map(|i| NameIdx::new(i as u32))
                .ok_or_else(|| line.error(format!("unknown name {name:?}")))
        }).collect()
    };
    if let Some(body) = wrap("frozenset({", "})") {
        return Ok(Constant::FrozenSet(constant_refs(body)?));
    }
    if text == "frozenset()" {
        return Ok(Constant::FrozenSet(constant_refs("")?));
    }
    if let Some(body) = wrap("slice(", ")") {
        let items = constant_refs(body)?;
        let &[start, stop, step] = items.as_ref() else { return Err(line.error("slice requires three parts")); };
        return Ok(Constant::Slice { start, stop, step });
    }
    if let Some(body) = wrap("dict_shape(", ")") {
        return Ok(Constant::DictShape(constant_refs(body)?));
    }
    if let Some(body) = wrap("template(", ")") {
        return Ok(Constant::Template(constant_refs(body)?));
    }
    if let Some(body) = wrap("kwnames(", ")") {
        return Ok(Constant::KwNames(name_refs(body)?));
    }
    if let Some(body) = wrap("pattern{", ")}") {
        let (positional, names) = line.split(body, ", (")?;
        return Ok(Constant::ClassPattern(ClassPattern { positional: line.number(positional)?, keywords: name_refs(names)? }));
    }
    if let Some(body) = wrap("(", ")") && !body.ends_with('j') {
        return Ok(Constant::Tuple(constant_refs(body)?));
    }
    if refs.is_some() { return Err(line.error("unexpected reference suffix")); }
    if let Some(value) = wrap("spec{", "}") {
        let (inputs, window) = if value.starts_with("base ") { (0, value) } else {
            let (flags, window) = line.split(value, ", ")?;
            (parse_bits(line, flags, [
                ("DEFAULTS", FunctionInputs::DEFAULTS.bits()),
                ("KWDEFAULTS", FunctionInputs::KWDEFAULTS.bits()),
                ("ANNOTATE", FunctionInputs::ANNOTATE.bits()),
                ("TYPE_PARAMS", FunctionInputs::TYPE_PARAMS.bits()),
            ])?, window)
        };
        let (window, env) = match window.split_once(", env r") {
            Some((window, env)) => (window, Some(env)),
            None => (window, None),
        };
        let (base, cells) = line.split(line.strip(window, "base r")?, ", cells ")?;
        let cells = line.number(cells)?;
        let env = match env {
            Some(env) => {
                let (slot, rest) = line.split(env, "[")?;
                let (len, targets) = line.split(rest, "]")?;
                let targets = match targets {
                    "" => Box::default(),
                    targets => line
                        .strip(targets, " at ")?
                        .split(' ')
                        .map(|target| line.number(target))
                        .collect::<Result<Box<[u32]>, _>>()?,
                };
                Some(EnvSpec { slot: line.number(slot)?, len: line.number(len)?, targets })
            }
            None => None,
        };
        return Ok(Constant::Function(FunctionSpec { inputs: FunctionInputs::from_bits_retain(inputs), base: line.number(base)?, cells, env }));
    }
    if let Some(body) = wrap("float_bits(", ")") {
        return Ok(Constant::Float(hex_bits(line, body)?));
    }
    if let Some(body) = wrap("complex_bits(", ")") {
        let (real, imag) = line.split(body, ", ")?;
        return Ok(Constant::Complex { real: hex_bits(line, real)?, imag: hex_bits(line, imag)? });
    }
    if let Some(value) = text.strip_prefix("intrinsic ") {
        return parse_intrinsic(line, value).map(Constant::Intrinsic);
    }
    match text {
        "None" => Ok(Constant::None),
        "Ellipsis" | "..." => Ok(Constant::Ellipsis),
        "undefined" => Ok(Constant::Undefined),
        "True" => Ok(Constant::Bool(true)),
        "False" => Ok(Constant::Bool(false)),
        "co_filename" => Ok(Constant::Filename),
        _ if text.starts_with(['\'', '"']) => quoted(line, text).map(Constant::Str),
        _ if text.starts_with("b'") || text.starts_with("b\"") => {
            let value = quoted(line, &text[1..])?;
            let bytes = value.as_py_str().code_points().map(|point| u8::try_from(point).map_err(|_| line.error("byte out of range"))).collect::<Result<_>>()?;
            Ok(Constant::Bytes(bytes))
        }
        _ => parse_numeric(line, text),
    }
}

fn hex_bits(line: Line<'_>, text: &str) -> Result<u64> {
    u64::from_str_radix(line.strip(text, "0x")?, 16).map_err(|_| line.error("invalid float bits"))
}

fn parse_numeric(line: Line<'_>, text: &str) -> Result<Constant> {
    let float = |value| match value {
        "nan" | "+nan" => Ok(f64::NAN), "-nan" => Ok(-f64::NAN),
        value => line.number::<f64>(value),
    };
    if let Some(parts) = text.strip_prefix('(').and_then(|text| text.strip_suffix("j)")) {
        let separator = parts.as_bytes().windows(2).position(|pair| !matches!(pair[0], b'e' | b'E') && matches!(pair[1], b'+' | b'-'));
        let at = 1 + separator.ok_or_else(|| line.error("expected a real and imaginary part"))?;
        let (real, imag) = parts.split_at(at);
        return Ok(Constant::complex(float(real)?, float(imag)?));
    }
    if let Some(imag) = text.strip_suffix('j') {
        return Ok(Constant::complex(0.0, float(imag)?));
    }
    let (integer, bigint) = text.strip_suffix('n').map_or((text, false), |text| (text, true));
    let (digits, negative) = integer.strip_prefix('-').map_or((integer, false), |digits| (digits, true));
    if !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()) {
        let value = if let Ok(value) = integer.parse() {
            Int::Small(value)
        } else {
            let mut ast = Ast::new("");
            let index = ast.const_int_digits(10, digits.as_bytes());
            let frontend::ast::Constant::Int(value) = ast.constant(index) else { unreachable!("integer literal") };
            let value = Int::from_literal(value);
            if negative { value.negated() } else { value }
        };
        return Ok(if bigint { Constant::BigInt(value) } else { Constant::Int(value) });
    }
    float(text).map(Constant::float)
}

fn parse_intrinsic(line: Line<'_>, text: &str) -> Result<Intrinsic> {
    macro_rules! variants {
        ($($name:ident),+ $(,)?) => {
            match text {
                $(stringify!($name) => Ok(Intrinsic::$name),)+
                _ => Err(line.error(format!("unknown intrinsic {text:?}"))),
            }
        };
    }
    variants!(
        StopAsyncIteration, PrintExpr, TypeVar, TypeVarWithBound, TypeVarWithConstraints,
        ParamSpec, TypeVarTuple, SetTypeParamDefault, SubscriptGeneric, TypeAlias, JsNew,
        JsDeleteProp, JsEnumKeys, JsConstructorResult, JsUnwrapExc, JsObjectRest, JsImport,
        JsControl, JsObjectSpread, JsObjectDefine, JsObjectWithProto, JsObjectAccessors, JsAwait, JsGetAsyncIterator,
        JsImportAsync, JsAddDisposable, JsDispose, JsReadonly, JsCloseIterator, JsDirectEval,
        JsPrivate, JsSetGlobal, JsRegExpLiteral, JsReferenceCall, JsReferenceApply,
    )
}
