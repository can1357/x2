//! Validation of canonical bytecode before the runtime trusts its operands and tables.

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fmt;

use abi::{CmpFlags, CommonConst, Op, Role, SiteKind, Span};

use crate::code::{
    CellSource, CodeFlags, CodeUnit, Constant, IterSite, MAX_FRAMESIZE, MAX_PARAMETERS,
    MembershipRegion,
};
use crate::decode::{Instruction, decode, projected_call, projected_resume};
use crate::live::{Graph, TempSets};
use crate::opflags::{
    FORMAT_HAS_SPEC, IMPORT_MODE_MASK, JS_BINOP_K_LEFT, JS_BR_CMP_CONST, JS_BR_CMP_CONST_LEFT,
    JS_BR_CMP_MAX, JS_BR_IF_TRUE, JS_OP_MAX, JS_OP_PREPARE_KEY, JS_UNARY_MAX, SUPER_JS,
    SUPER_TWO_ARGS,
};

/// A violated bytecode invariant, with the offending code object and word offset.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct VerifyError {
    /// Qualified name of the invalid code object.
    pub qualname: Box<str>,
    /// Instruction offset, or no offset for an invariant of the whole unit.
    pub pc: Option<u32>,
    /// Stable rule identifier from the code-generation contract.
    pub rule: &'static str,
    /// Explanation of the violated invariant.
    pub detail: String,
}

impl fmt::Display for VerifyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.pc {
            Some(pc) => write!(
                f,
                "{} pc {pc}: {}: {}",
                self.qualname, self.rule, self.detail
            ),
            None => write!(f, "{} pc -: {}: {}", self.qualname, self.rule, self.detail),
        }
    }
}

impl Error for VerifyError {}

/// Verifies a canonical code unit and all its descendants without executing any code.
pub fn verify(code: &CodeUnit) -> Result<(), VerifyError> {
    verify_unit(code)?;
    // Neither nested code nor nested constants consume the native call stack.
    let mut pending: Vec<_> = code.children.iter().rev().collect();
    while let Some(child) = pending.pop() {
        verify_unit(child).map_err(|error| VerifyError {
            qualname: error.qualname.clone(),
            pc: error.pc,
            rule: "children",
            detail: error.to_string(),
        })?;
        pending.extend(child.children.iter().rev());
    }
    Ok(())
}

fn error(
    code: &CodeUnit,
    pc: Option<u32>,
    rule: &'static str,
    detail: impl Into<String>,
) -> VerifyError {
    VerifyError {
        qualname: code.qualname.clone(),
        pc,
        rule,
        detail: detail.into(),
    }
}

/// `Sites::fields` names attribute sites, each once, ascending.
fn verify_field_sites(code: &CodeUnit) -> Result<(), VerifyError> {
    let fields = &code.sites.fields;
    if fields.iter().any(|&site| site as usize >= code.sites.attr.len()) || !fields.is_sorted_by(|a, b| a < b) {
        return Err(error(code, None, "site", "field sites must be ascending attribute sites"));
    }
    Ok(())
}

fn verify_unit(code: &CodeUnit) -> Result<(), VerifyError> {
    let instructions =
        decode(&code.code).map_err(|failure| error(code, failure.pc, "decode", failure.detail))?;
    if code.code.first().and_then(|word| word.op()) != Some(Op::ENTER) {
        return Err(error(
            code,
            Some(0),
            "enter",
            "first word must be an unprefixed ENTER",
        ));
    }
    verify_frame(code)?;
    verify_constants(code)?;
    verify_field_sites(code)?;
    let mut sites = SiteUses::default();
    let mut backwards = BTreeSet::new();
    let mut call_ex = BTreeMap::new();
    let mut resumed = false;
    for (index, ins) in instructions.iter().enumerate() {
        let pc = Some(ins.pc);
        if index != 0 && ins.op == Op::ENTER {
            return Err(error(
                code,
                pc,
                "enter",
                "ENTER occurs after the first instruction",
            ));
        }
        verify_kind(code, ins, &mut resumed)?;
        for field in ins.fields {
            let value = field.value as u64;
            match field.role {
                Role::Unused if value != 0 => {
                    return Err(error(code, pc, "unused", "unused operand is nonzero"));
                }
                Role::Reg(_) if value >= u64::from(code.framesize) => {
                    return Err(error(
                        code,
                        pc,
                        "reg",
                        format!("register r{value} exceeds the frame"),
                    ));
                }
                Role::Reg(_) if touches_virtual_name(code, value as u32, value + 1) => {
                    return Err(error(code, pc, "reg", "operand names a virtual tuple slot"));
                }
                Role::Window(_, span) => verify_window(code, ins, value, span)?,
                Role::Const if value >= code.consts.len() as u64 => {
                    return Err(error(
                        code,
                        pc,
                        "const",
                        format!("constant K{value} is absent"),
                    ));
                }
                Role::Name if value >= code.names.len() as u64 => {
                    return Err(error(code, pc, "name", format!("name N{value} is absent")));
                }
                Role::Cell if value >= code.cells.len() as u64 => {
                    return Err(error(code, pc, "cell", format!("cell U{value} is absent")));
                }
                // A captured value has no cell to store into or empty: it is only read.
                Role::Cell
                    if matches!(code.cells[value as usize].source, CellSource::Value(_))
                        && !matches!(ins.op, Op::LOAD_CELL | Op::CELL_REF) =>
                {
                    return Err(error(code, pc, "cell", format!("cell U{value} holds a captured value")));
                }
                Role::Site(kind) => sites.record(code, ins, kind, value as u32)?,
                Role::Flags => verify_flags(code, ins, field.value as u32)?,
                _ => {}
            }
        }
        verify_local_operands(code, ins)?;
        verify_constant_operands(code, ins)?;
        verify_delegation(code, &instructions, index)?;
        if ins.op == Op::YIELD {
            use crate::opflags::{YIELD_JS_AWAIT_CALL_ITEM, YIELD_JS_AWAIT_NEXT_ITEM};
            let flag = ins.value(2);
            if matches!(flag, YIELD_JS_AWAIT_NEXT_ITEM | YIELD_JS_AWAIT_CALL_ITEM)
                && projected_resume(&instructions, index).is_none()
            {
                return Err(error(code, pc, "yield", "projected await must precede a one-word JMP and a continuation"));
            }
            if flag == YIELD_JS_AWAIT_CALL_ITEM
                && (ins.value(0) < code.nlocals
                    || ins.value(1) != ins.value(0)
                    || index.checked_sub(2).and_then(|call| projected_call(&instructions, call)) != Some(index))
            {
                return Err(error(code, pc, "yield", "projected call must consume its private method result"));
            }
        }
        if let Some((target, displacement)) = ins.jump() {
            if !(0..=i64::from(u32::MAX)).contains(&target)
                || !boundary(&instructions, target as u32)
            {
                return Err(error(
                    code,
                    pc,
                    "jump",
                    format!("target {target} is not an instruction start"),
                ));
            }
            if displacement < 0 {
                let target = target as u32;
                if !code.loops.contains(&target) {
                    return Err(error(
                        code,
                        pc,
                        "jump",
                        format!("backward target {target} is missing from loops"),
                    ));
                }
                backwards.insert(target);
            }
        }
        if ins.op == Op::CALL_EX {
            call_ex.insert(ins.value(1), ins.pc);
        }
    }
    if code.flags.is_resumable() && !resumed {
        return Err(error(code, Some(0), "kind", "resumable code has no RESUME"));
    }
    for ins in &instructions {
        if ins.op == Op::DICT_MERGE {
            let a = ins.value(0);
            if a < 3 || call_ex.get(&(a - 1)).is_none_or(|&pc| pc <= ins.pc) {
                return Err(error(
                    code,
                    Some(ins.pc),
                    "merge",
                    "DICT_MERGE has no later CALL_EX for its keyword pack",
                ));
            }
        }
    }
    verify_site_names(code)?;
    if let Some(last) = instructions.last()
        && !matches!(
            last.op,
            Op::RETURN | Op::RETURN_NONE | Op::RAISE | Op::RERAISE | Op::JMP | Op::ASSERT_FAIL
        )
    {
        return Err(error(
            code,
            Some(last.pc),
            "fallthrough",
            "last instruction can fall off the code",
        ));
    }
    verify_tables(code, &instructions, &backwards)?;
    verify_live_tops(code, &instructions)
}

fn boundary(instructions: &[Instruction], pc: u32) -> bool {
    instructions.binary_search_by_key(&pc, |ins| ins.pc).is_ok()
}

fn verify_frame(code: &CodeUnit) -> Result<(), VerifyError> {
    // Do not call param_count(): untrusted u32 argument counts can overflow its addition.
    let params = u64::from(code.param_base())
        + u64::from(code.argcount)
        + u64::from(code.kwonly)
        + u64::from(code.flags.contains(CodeFlags::VARARGS))
        + u64::from(code.flags.contains(CodeFlags::VARKEYWORDS))
        + u64::from(code.flags.contains(CodeFlags::JS_ARGUMENTS))
        + u64::from(code.flags.contains(CodeFlags::JS_ARGC));
    if code.framesize > MAX_FRAMESIZE {
        return Err(error(
            code,
            None,
            "frame",
            format!(
                "frame size {} exceeds the {MAX_FRAMESIZE} registers the encoding can address",
                code.framesize
            ),
        ));
    }
    if code.argcount > MAX_PARAMETERS || code.kwonly > MAX_PARAMETERS {
        return Err(error(
            code,
            None,
            "frame",
            format!("more than {MAX_PARAMETERS} positional or keyword-only parameters"),
        ));
    }
    if code.slot_names.len() as u64 != u64::from(code.nlocals)
        || code.nlocals > code.framesize
        || params > u64::from(code.nlocals)
        || code.posonly > code.argcount
    {
        return Err(error(
            code,
            None,
            "frame",
            "inconsistent fixed slots, frame size or parameter counts",
        ));
    }
    let mut closure = 0_u64;
    let mut owned = BTreeSet::new();
    // A JavaScript function reads a shared environment at that tuple's indices, which are
    // distinct but neither consecutive nor ordered.
    let mut entries = BTreeSet::new();
    let js = code.flags.contains(CodeFlags::JS);
    let uses_lazy_cells = code
        .cells
        .iter()
        .any(|cell| matches!(cell.source, CellSource::LazySlot(_)));
    for cell in &code.cells {
        if uses_lazy_cells
            && let Some(slot) = cell.source.local_slot()
            && !owned.insert(slot)
        {
            return Err(error(
                code,
                None,
                "frame",
                "multiple cell descriptors use a lazy code unit's slot",
            ));
        }
        match cell.source {
            CellSource::Slot(slot) if closure == 0 && slot < code.nlocals => {}
            CellSource::LazySlot(slot)
                if closure == 0 && slot < code.nlocals && code.flags.contains(CodeFlags::JS) => {}
            CellSource::Closure(index) if u64::from(index) == closure && !js => closure += 1,
            CellSource::Closure(index) | CellSource::Value(index) if js && entries.insert(index) => {
                closure += 1;
            }
            _ => {
                return Err(error(
                    code,
                    None,
                    "frame",
                    "cells must have valid slots followed by distinct closure indices, consecutive in Python code",
                ));
            }
        }
    }
    if code
        .slot_names
        .iter()
        .chain(code.cells.iter().map(|cell| &cell.name))
        .any(|name| name.index() >= code.names.len())
    {
        return Err(error(
            code,
            None,
            "name",
            "slot or cell descriptor references an absent name",
        ));
    }
    if !code.virtual_tuples.is_empty() {
        owned.extend(code.cells.iter().filter_map(|cell| cell.source.local_slot()));
        verify_virtual_tuples(code, params as u32, owned)?;
    }
    Ok(())
}

/// Virtual slots are disjoint non-parameter, non-cell slots with hidden components.
fn verify_virtual_tuples(
    code: &CodeUnit,
    clear_start: u32,
    mut occupied: BTreeSet<u32>,
) -> Result<(), VerifyError> {
    let bad = || error(code, None, "frame", "invalid virtual tuple slot layout");
    if code.flags.contains(CodeFlags::JS) || !code.flags.contains(CodeFlags::OPTIMIZED) {
        return Err(bad());
    }
    let hidden = |slot: u32| code.name(code.slot_names[slot as usize]).starts_with('.');
    let mut next_slot = clear_start;
    let mut next_component = clear_start;
    for tuple in &code.virtual_tuples {
        let end = tuple.first.checked_add(tuple.len).ok_or_else(bad)?;
        if !(1..=8).contains(&tuple.len)
            || tuple.slot < next_slot
            || tuple.slot >= code.nlocals
            || tuple.first < next_component
            || end > code.nlocals
            || !occupied.insert(tuple.slot)
            || !(tuple.first..end).all(|slot| hidden(slot) && occupied.insert(slot))
        {
            return Err(bad());
        }
        next_slot = tuple.slot + 1;
        next_component = end;
    }
    Ok(())
}

fn verify_constants(code: &CodeUnit) -> Result<(), VerifyError> {
    let mut children = BTreeSet::new();
    for (index, constant) in code.consts.iter().enumerate() {
        match constant {
            Constant::Tuple(items) | Constant::FrozenSet(items) | Constant::Template(items) => {
                for item in items {
                    if item.index() >= index {
                        return Err(error(
                            code,
                            None,
                            "consts-order",
                            format!("K{index} references a non-earlier constant"),
                        ));
                    }
                    if matches!(constant, Constant::Template(_))
                        && !matches!(code.consts.get(item.index()), Some(Constant::Str(_)))
                    {
                        return Err(error(
                            code,
                            None,
                            "consts-order",
                            "Template contains a non-Str constant",
                        ));
                    }
                }
            }
            Constant::Slice { start, stop, step } => {
                if [start, stop, step].iter().any(|part| part.index() >= index) {
                    return Err(error(
                        code,
                        None,
                        "consts-order",
                        format!("K{index} references a non-earlier constant"),
                    ));
                }
            }
            Constant::DictShape(keys) => {
                // Replaced key constants need not be strings, or even hashable. The
                // descriptor must still name distinct earlier, non-private pool slots.
                let mut distinct = BTreeSet::new();
                for key in keys {
                    if key.index() >= index
                        || !distinct.insert(key.index())
                        || matches!(
                            code.consts[key.index()],
                            Constant::Function(_)
                                | Constant::KwNames(_)
                                | Constant::DictShape(_)
                                | Constant::ClassPattern(_)
                        )
                    {
                        return Err(error(
                            code,
                            None,
                            "consts-order",
                            "invalid DictShape key index",
                        ));
                    }
                }
            }
            Constant::KwNames(names) => {
                verify_constant_names(code, names.iter().map(|name| name.index()))?;
            }
            Constant::ClassPattern(pattern) => {
                verify_constant_names(code, pattern.keywords.iter().map(|name| name.index()))?;
            }
            Constant::Code(child) => {
                if *child as usize >= code.children.len() || !children.insert(*child) {
                    return Err(error(
                        code,
                        None,
                        "consts-order",
                        "Code must reference a distinct existing child",
                    ));
                }
            }
            Constant::Function(spec) => {
                let end =
                    u64::from(spec.base) + u64::from(spec.inputs.len()) + u64::from(spec.cells);
                if end > u64::from(code.framesize) {
                    return Err(error(
                        code,
                        None,
                        "consts-order",
                        "Function input window exceeds the frame",
                    ));
                }
                // A shared environment lives in a fixed slot below the window, has room
                // for every target and takes one target per window entry.
                if let Some(env) = &spec.env
                    && (env.slot >= code.nlocals
                        || env.slot >= spec.base
                        || env.len == 0
                        || env.targets.len() as u64 != u64::from(spec.cells)
                        || !spec.inputs.is_empty()
                        || env.targets.iter().any(|&target| target >= env.len))
                {
                    return Err(error(
                        code,
                        None,
                        "consts-order",
                        "Function environment is not a fixed slot with in-range targets",
                    ));
                }
            }
            _ => {}
        }
    }
    if children.len() != code.children.len() {
        return Err(error(
            code,
            None,
            "consts-order",
            "each child must have exactly one Code constant",
        ));
    }
    if code
        .docstring
        .is_some_and(|index| index.index() >= code.consts.len())
    {
        return Err(error(
            code,
            None,
            "const",
            "docstring references an absent constant",
        ));
    }
    Ok(())
}

fn verify_constant_names(
    code: &CodeUnit,
    mut names: impl Iterator<Item = usize>,
) -> Result<(), VerifyError> {
    if names.any(|name| name >= code.names.len()) {
        return Err(error(
            code,
            None,
            "consts-order",
            "constant descriptor references an absent name",
        ));
    }
    Ok(())
}

fn verify_local_operands(code: &CodeUnit, ins: &Instruction) -> Result<(), VerifyError> {
    let slot = match ins.op {
        Op::LOAD_LOCAL => ins.value(1),
        Op::DELETE_LOCAL | Op::MAKE_CELL => ins.value(0),
        _ => return Ok(()),
    };
    if slot >= code.nlocals {
        return Err(error(
            code,
            Some(ins.pc),
            "reg",
            format!("local r{slot} is outside the fixed slots"),
        ));
    }
    Ok(())
}

fn touches_virtual_name(code: &CodeUnit, start: u32, end: u64) -> bool {
    let tuples = &code.virtual_tuples;
    let index = tuples.partition_point(|tuple| tuple.slot < start);
    tuples.get(index).is_some_and(|tuple| u64::from(tuple.slot) < end)
}

fn verify_window(
    code: &CodeUnit,
    ins: &Instruction,
    base: u64,
    span: Span,
) -> Result<(), VerifyError> {
    let count = ins.count();
    let size = match span {
        Span::Fixed(size) => u64::from(size),
        Span::Count | Span::Call => count,
        Span::Pairs => count * 2,
        Span::UnpackEx => count + 1 + u64::from(ins.value(3)),
        Span::CallMethod => count + 1,
        Span::CallEx => 0,
    };
    let call = matches!(span, Span::Call | Span::CallMethod | Span::CallEx);
    // Empty data windows touch no slots; calls still touch their four-slot header.
    if ((size != 0 || call) && base + size > u64::from(code.framesize))
        || (call && base < 4)
        || (span == Span::CallEx && ins.value(1) != ins.value(2))
        || (ins.op == Op::BUILD_SLICE && !matches!(count, 2 | 3))
    {
        return Err(error(
            code,
            Some(ins.pc),
            "window",
            format!("{span:?} window r{base} + {size} is invalid"),
        ));
    }
    let start = if call { base - 4 } else { base };
    if touches_virtual_name(code, start as u32, base + size) {
        return Err(error(code, Some(ins.pc), "window", "window covers a virtual tuple slot"));
    }
    Ok(())
}

fn verify_flags(code: &CodeUnit, ins: &Instruction, value: u32) -> Result<(), VerifyError> {
    let valid = match ins.op {
        Op::LOAD_BOOL | Op::ASSERT_FAIL => value <= 1,
        Op::YIELD => value <= 1 || (matches!(
                value,
                crate::opflags::YIELD_JS_AWAIT
                    | crate::opflags::YIELD_JS_AWAIT_NEXT
                    | crate::opflags::YIELD_JS_AWAIT_NEXT_ITEM
                    | crate::opflags::YIELD_JS_AWAIT_CALL_ITEM
            )
            && code.flags.contains(CodeFlags::JS)
            && code.flags.intersects(CodeFlags::ASYNC_GENERATOR | CodeFlags::COROUTINE)),
        Op::MAKE_CELL if code.flags.contains(CodeFlags::JS) => {
            let lazy = code
                .cells
                .iter()
                .any(|cell| cell.source == CellSource::LazySlot(ins.value(0)));
            if lazy {
                matches!(value, 2 | 3)
            } else {
                value <= 1
            }
        }
        Op::MAKE_CELL => value <= 1,
        Op::RESUME | Op::RERAISE => value == 0,
        Op::RAISE => {
            matches!(value, 0 | 1 | 3) || (value == 5 && code.flags.contains(CodeFlags::JS))
        }
        Op::LOAD_COMMON_CONST => u8::try_from(value)
            .ok()
            .and_then(CommonConst::from_u8)
            .is_some(),
        Op::CMP_K => u8::try_from(value)
            .ok()
            .and_then(CmpFlags::from_u8)
            .is_some_and(|flags| flags.sense() == abi::BranchSense::IfTrue),
        Op::BR_CMP_VV | Op::BR_CMP_VK => u8::try_from(value)
            .ok()
            .and_then(CmpFlags::from_u8)
            .is_some_and(|flags| !flags.constant_left() || ins.op == Op::BR_CMP_VK),
        Op::FORMAT_VALUE => {
            value <= 7 && (value & FORMAT_HAS_SPEC != 0 || ins.value(1) == ins.value(2))
        }
        Op::BUILD_INTERPOLATION => value <= 3,
        Op::TRY_COUNT_RANGE_BIT => value & 63 < 46 && value >> 6 <= 46,
        Op::LOAD_SUPER_ATTR | Op::LOAD_SUPER_METHOD => value <= SUPER_TWO_ARGS | SUPER_JS,
        Op::IMPORT_NAME => value & IMPORT_MODE_MASK != IMPORT_MODE_MASK,
        Op::JS_BINOP => value <= JS_OP_MAX || value == JS_OP_PREPARE_KEY,
        Op::JS_BINOP_K => value & !JS_BINOP_K_LEFT <= JS_OP_MAX,
        Op::JS_UNARY => {
            value <= JS_UNARY_MAX
                && (value != crate::opflags::JS_UNARY_SLOPPY_THIS || ins.value(0) == ins.value(1))
        }
        Op::JS_BR_TRUTHY => value <= JS_BR_IF_TRUE,
        Op::JS_BR_CMP => {
            value & !(JS_BR_CMP_MAX | JS_BR_CMP_CONST | JS_BR_CMP_CONST_LEFT) == 0
                && (value & JS_BR_CMP_CONST_LEFT == 0 || value & JS_BR_CMP_CONST != 0)
        }
        _ => false,
    };
    if !valid {
        return Err(error(
            code,
            Some(ins.pc),
            "flags",
            format!("invalid {} flags {value}", ins.op.name()),
        ));
    }
    Ok(())
}

fn verify_constant_operands(code: &CodeUnit, ins: &Instruction) -> Result<(), VerifyError> {
    let pc = Some(ins.pc);
    match ins.op {
        Op::MAKE_FUNCTION => {
            let (Some(Constant::Code(child)), Some(Constant::Function(spec))) = (
                code.consts.get(ins.value(1) as usize),
                code.consts.get(ins.value(2) as usize),
            ) else {
                return Err(error(
                    code,
                    pc,
                    "const",
                    "MAKE_FUNCTION requires Code and Function constants",
                ));
            };
            let Some(child) = code.children.get(*child as usize) else {
                return Err(error(
                    code,
                    pc,
                    "consts-order",
                    "Code references an absent child",
                ));
            };
            let mut entries = child.cells.iter().filter_map(|cell| cell.source.closure_entry());
            let fits = match &spec.env {
                // The child reads the shared environment at its own indices.
                Some(env) => entries.all(|entry| entry < env.len),
                None => u64::from(spec.cells) == entries.count() as u64,
            };
            if !fits {
                return Err(error(
                    code,
                    pc,
                    "consts-order",
                    "Function cell count differs from the child's closure size",
                ));
            }
        }
        Op::MATCH_CLASS
            if !matches!(
                code.consts.get(ins.value(3) as usize),
                Some(Constant::ClassPattern(_))
            ) =>
        {
            return Err(error(
                code,
                pc,
                "const",
                "MATCH_CLASS requires a ClassPattern constant",
            ));
        }
        Op::BUILD_DICT_SHAPE => {
            if !matches!(code.consts.get(ins.value(3) as usize), Some(Constant::DictShape(names)) if names.len() as u64 == ins.count())
            {
                return Err(error(
                    code,
                    pc,
                    "const",
                    "BUILD_DICT_SHAPE requires a DictShape with C names",
                ));
            }
        }
        Op::BUILD_TEMPLATE => {
            if !matches!(code.consts.get(ins.value(3) as usize), Some(Constant::Template(items)) if items.len() as u64 == u64::from(ins.value(2)) + 1)
            {
                return Err(error(
                    code,
                    pc,
                    "const",
                    "BUILD_TEMPLATE requires a Template with C+1 strings",
                ));
            }
        }
        Op::LOAD_CONST
            if matches!(
                code.consts.get(ins.value(1) as usize),
                Some(
                    Constant::Function(_)
                        | Constant::ClassPattern(_)
                        | Constant::KwNames(_)
                        | Constant::DictShape(_)
                )
            ) =>
        {
            return Err(error(
                code,
                pc,
                "const",
                "LOAD_CONST cannot expose a private descriptor",
            ));
        }
        _ => {}
    }
    Ok(())
}

fn verify_kind(code: &CodeUnit, ins: &Instruction, resumed: &mut bool) -> Result<(), VerifyError> {
    let kinds = CodeFlags::GENERATOR | CodeFlags::COROUTINE | CodeFlags::ASYNC_GENERATOR;
    if (code.flags.bits() & kinds.bits()).count_ones() > 1 {
        return Err(error(
            code,
            Some(ins.pc),
            "kind",
            "multiple resumable kind flags",
        ));
    }
    let resumable = code.flags.is_resumable();
    if matches!(ins.op, Op::YIELD | Op::SEND | Op::RESUME) && !resumable {
        return Err(error(
            code,
            Some(ins.pc),
            "kind",
            "suspension instruction in non-resumable code",
        ));
    }
    if ins.op == Op::RESUME {
        if *resumed {
            return Err(error(
                code,
                Some(ins.pc),
                "kind",
                "multiple RESUME instructions",
            ));
        }
        *resumed = true;
    } else if resumable && !*resumed && !matches!(ins.op, Op::ENTER | Op::MAKE_CELL) {
        return Err(error(
            code,
            Some(ins.pc),
            "kind",
            "RESUME must directly follow the cell prologue",
        ));
    }
    if code.flags.contains(CodeFlags::OPTIMIZED)
        && matches!(
            ins.op,
            Op::LOAD_NAME | Op::STORE_NAME | Op::DELETE_NAME | Op::LOAD_LOCALS | Op::IMPORT_STAR
        )
    {
        return Err(error(
            code,
            Some(ins.pc),
            "kind",
            "namespace instruction in optimized code",
        ));
    }
    Ok(())
}

fn verify_delegation(
    code: &CodeUnit,
    instructions: &[Instruction],
    index: usize,
) -> Result<(), VerifyError> {
    let ins = &instructions[index];
    if ins.op == Op::SEND {
        let a = ins.value(0);
        let valid = a > 0
            && ins.value(1) == a - 1
            && ins.value(2) == a
            && instructions.get(index + 1).is_some_and(|next| {
                next.op == Op::YIELD
                    && next.value(0) == a
                    && next.value(1) == a
                    && next.value(2) == 1
            });
        if !valid {
            return Err(error(
                code,
                Some(ins.pc),
                "delegate",
                "SEND requires adjacent delegate/value registers and a delegated YIELD",
            ));
        }
    }
    if ins.op == Op::YIELD && ins.value(2) == 1 {
        // A narrow delegated YIELD resumes at its SEND (pc - 2); a WIDE one resumes at the
        // next instruction, which must jump back to the SEND.
        let wide = ins.next - ins.pc > 1;
        let valid = index
            .checked_sub(1)
            .and_then(|index| instructions.get(index))
            .is_some_and(|previous| {
                previous.op == Op::SEND
                    && previous.value(0) == ins.value(0)
                    && ins.value(0) == ins.value(1)
                    && (!wide
                        || instructions.get(index + 1).is_some_and(|next| {
                            next.op == Op::JMP
                                && next
                                    .jump()
                                    .is_some_and(|(target, _)| target == i64::from(previous.pc))
                        }))
            });
        if !valid {
            return Err(error(
                code,
                Some(ins.pc),
                "delegate",
                "delegated YIELD must directly follow SEND",
            ));
        }
    }
    Ok(())
}

#[derive(Default)]
struct SiteUses {
    unique: BTreeSet<(u8, u32)>,
    iter: BTreeSet<(u32, u8)>,
}

impl SiteUses {
    fn record(
        &mut self,
        code: &CodeUnit,
        ins: &Instruction,
        kind: SiteKind,
        index: u32,
    ) -> Result<(), VerifyError> {
        let (tag, length) = match kind {
            SiteKind::Attr => (0, code.sites.attr.len() as u64),
            SiteKind::Global => (1, code.sites.global.len() as u64),
            SiteKind::Call => (2, code.sites.call.len() as u64),
            SiteKind::Item => (3, u64::from(code.sites.item)),
            SiteKind::Iter => (4, code.sites.iter.len() as u64),
        };
        if u64::from(index) >= length {
            return Err(error(
                code,
                Some(ins.pc),
                "site",
                format!("{kind:?} site {index} is absent"),
            ));
        }
        if kind == SiteKind::Iter {
            self.iterator(code, ins, index)?;
        } else if !self.unique.insert((tag, index)) {
            return Err(error(
                code,
                Some(ins.pc),
                "site",
                format!("{kind:?} site {index} is reused"),
            ));
        }
        if kind == SiteKind::Call {
            let site = &code.sites.call[index as usize];
            if ins.op == Op::CALL_KW || (ins.op == Op::CALL_METHOD && site.kwnames.is_some()) {
                if !matches!(site.kwnames.and_then(|index| code.consts.get(index.index())), Some(Constant::KwNames(names)) if names.len() as u64 <= ins.count())
                {
                    return Err(error(
                        code,
                        Some(ins.pc),
                        "site",
                        "keyword call requires KwNames with no more names than arguments",
                    ));
                }
            } else if site.kwnames.is_some() {
                return Err(error(
                    code,
                    Some(ins.pc),
                    "site",
                    "non-keyword call site has kwnames",
                ));
            }
        }
        if ins.op == Op::LOAD_BUILD_CLASS {
            let name = code.sites.global[index as usize];
            if code
                .names
                .get(name.index())
                .is_none_or(|name| &**name != "__build_class__")
            {
                return Err(error(
                    code,
                    Some(ins.pc),
                    "site",
                    "LOAD_BUILD_CLASS site must name __build_class__",
                ));
            }
        }
        Ok(())
    }

    fn iterator(
        &mut self,
        code: &CodeUnit,
        ins: &Instruction,
        index: u32,
    ) -> Result<(), VerifyError> {
        let kind = code.sites.iter[index as usize];
        let step = match (kind, ins.op) {
            (IterSite::For | IterSite::YieldFrom, Op::GET_ITER)
            | (IterSite::AsyncFor, Op::GET_AITER) => 0,
            (IterSite::For, Op::ITER_NEXT) | (IterSite::AsyncFor, Op::AITER_NEXT) => 1,
            _ => {
                return Err(error(
                    code,
                    Some(ins.pc),
                    "site",
                    "iterator site kind does not match the opcode",
                ));
            }
        };
        if !self.iter.insert((index, step)) {
            return Err(error(
                code,
                Some(ins.pc),
                "site",
                "iterator site has multiple producers or steps",
            ));
        }
        Ok(())
    }
}

fn verify_site_names(code: &CodeUnit) -> Result<(), VerifyError> {
    if code
        .sites
        .attr
        .iter()
        .chain(&code.sites.global)
        .any(|name| name.index() >= code.names.len())
    {
        return Err(error(
            code,
            None,
            "name",
            "site descriptor references an absent name",
        ));
    }
    Ok(())
}

/// Membership regions (codegen.md §2.2.3) only drive `dis`'s presentation, which places up
/// to three CPython instructions on the region's words and hides the rest: each region
/// starts with a compare-and-branch, spans at least three words, ends at an instruction start
/// and follows the previous one; a condition's jump goes to an instruction start; and no
/// jump from outside the region and no exception-table boundary lands inside it.
fn verify_membership(code: &CodeUnit, instructions: &[Instruction]) -> Result<(), VerifyError> {
    if code.membership.is_empty() {
        return Ok(());
    }
    let length = code.code.len() as u32;
    let mut previous_end = 0;
    for region in &code.membership {
        let starts_chain = instructions
            .binary_search_by_key(&region.start, |ins| ins.pc)
            .is_ok_and(|index| matches!(instructions[index].op, Op::BR_CMP_VV | Op::BR_CMP_VK));
        if region.start < previous_end
            || !starts_chain
            || region.end.saturating_sub(region.start) < 3
            || !(region.end == length || boundary(instructions, region.end))
            || !(1..=MembershipRegion::MAX_ITEMS).contains(&region.items)
            || region
                .jump
                .is_some_and(|jump| !boundary(instructions, jump.target))
        {
            return Err(error(
                code,
                Some(region.start),
                "membership",
                "invalid membership region",
            ));
        }
        previous_end = region.end;
    }
    // The region holding `pc`, if any.
    let region = |pc: u32| {
        let index = code.membership.partition_point(|region| region.start <= pc);
        index
            .checked_sub(1)
            .map(|index| code.membership[index])
            .filter(|region| pc < region.end)
    };
    let interior = |pc: u32| region(pc).is_some_and(|region| pc != region.start);
    let entered = instructions.iter().any(|ins| {
        region(ins.pc).is_none()
            && ins
                .jump()
                .is_some_and(|(target, _)| u32::try_from(target).is_ok_and(interior))
    });
    let split = code
        .exceptions
        .iter()
        .any(|entry| interior(entry.start) || interior(entry.end) || interior(entry.target));
    if entered || split {
        return Err(error(
            code,
            None,
            "membership",
            "a jump or exception boundary lands inside a membership region",
        ));
    }
    Ok(())
}

fn verify_tables(
    code: &CodeUnit,
    instructions: &[Instruction],
    backwards: &BTreeSet<u32>,
) -> Result<(), VerifyError> {
    let length = code.code.len() as u32;
    let mut previous_end = 0;
    for entry in &code.exceptions {
        if entry.start < previous_end
            || entry.start >= entry.end
            || !boundary(instructions, entry.start)
            || !(entry.end == length || boundary(instructions, entry.end))
            || !boundary(instructions, entry.target)
            || (entry.start..entry.end).contains(&entry.target)
            || entry.exc_dst >= code.framesize
            || touches_virtual_name(code, entry.exc_dst, u64::from(entry.exc_dst) + 1)
        {
            return Err(error(
                code,
                Some(entry.start),
                "exceptions",
                "invalid exception range, handler or destination",
            ));
        }
        previous_end = entry.end;
    }
    verify_membership(code, instructions)?;
    if code.positions.first().is_none_or(|entry| entry.pc != 0) {
        return Err(error(
            code,
            Some(0),
            "positions",
            "position table must start at pc 0",
        ));
    }
    let mut previous = None;
    for entry in &code.positions {
        if previous.is_some_and(|pc| entry.pc <= pc) || !boundary(instructions, entry.pc) {
            return Err(error(
                code,
                Some(entry.pc),
                "positions",
                "position PCs must be strictly increasing instruction starts",
            ));
        }
        previous = Some(entry.pc);
    }
    previous = None;
    for &pc in &code.loops {
        if previous.is_some_and(|previous| pc <= previous)
            || !boundary(instructions, pc)
            || !backwards.contains(&pc)
        {
            return Err(error(
                code,
                Some(pc),
                "loops",
                "loop PCs must be sorted unique backward-jump targets",
            ));
        }
        previous = Some(pc);
    }
    Ok(())
}

/// Rule `live`: the live-top table (codegen.md §1.3).
///
/// An empty table is accepted (the collector then scans whole frames). Otherwise every word
/// has an entry, an instruction's words agree, every entry lies in `nlocals ..= framesize`
/// and covers every register the instruction touches, and no instruction reads a temporary
/// that may have been above the live top of an instruction since it was last written: the
/// collector clears such a slot to `None`. A call also leaves every caller register from its
/// frame header up (except its result) dead, because the callee frame overwrites them.
fn verify_live_tops(code: &CodeUnit, instructions: &[Instruction]) -> Result<(), VerifyError> {
    if code.live_tops.is_empty() {
        return Ok(());
    }
    if code.live_tops.len() != code.code.len() {
        return Err(error(
            code,
            None,
            "live",
            "the live-top table needs one entry per code word",
        ));
    }
    let graph = Graph::new(code, instructions).ok_or_else(|| {
        error(
            code,
            None,
            "live",
            "an operand or edge does not fit the frame",
        )
    })?;
    let mut tops = Vec::with_capacity(instructions.len());
    for (index, ins) in instructions.iter().enumerate() {
        let words = &code.live_tops[ins.pc as usize..ins.next as usize];
        let top = u32::from(words[0]);
        if words.iter().any(|&word| u32::from(word) != top) {
            return Err(error(
                code,
                Some(ins.pc),
                "live",
                "the words of one instruction have different live tops",
            ));
        }
        if top < code.nlocals || top > code.framesize {
            return Err(error(
                code,
                Some(ins.pc),
                "live",
                format!("live top {top} is outside nlocals ..= framesize"),
            ));
        }
        let end = graph.effects[index].end();
        if end > top {
            return Err(error(
                code,
                Some(ins.pc),
                "live",
                format!("r{} is touched at or above the live top {top}", end - 1),
            ));
        }
        tops.push(top);
    }
    verify_live_reads(code, instructions, &graph, &tops)
}

/// Forward may-analysis for rule `live`: per basic block, the temporaries that may hold a
/// written value (`written`) and those that may have lost it since (`lost`).
///
/// Only block entries keep sets; a block's instructions update one running state in place.
/// A block is queued again only when an edge grew its entry sets, and sets only grow, so the
/// work is bounded by blocks × temporaries × block length. The sets stop at the highest live
/// top (every read lies below its instruction's top), so the cost does not depend on the
/// `framesize` a corrupted unit claims.
fn verify_live_reads(
    code: &CodeUnit,
    instructions: &[Instruction],
    graph: &Graph,
    tops: &[u32],
) -> Result<(), VerifyError> {
    let count = instructions.len();
    let limit = tops.iter().copied().max().unwrap_or(code.nlocals);
    // A block starts at every instruction that does not have its predecessor's edge as its
    // only incoming edge.
    let mut incoming = vec![0_u32; count];
    let mut leader = vec![false; count];
    for index in 0..count {
        for edge in graph.edges(index) {
            incoming[edge.to] = incoming[edge.to].saturating_add(1);
            if edge.to != index + 1 {
                leader[edge.to] = true;
            }
        }
    }
    let mut row_of = vec![usize::MAX; count];
    let mut rows = 0;
    let starts = leader.iter_mut().zip(&incoming).zip(&mut row_of);
    for (index, ((leads, &incoming), row)) in starts.enumerate() {
        *leads |= index == 0 || incoming != 1;
        if *leads {
            *row = rows;
            rows += 1;
        }
    }
    let layout = TempSets::below(code, 0, limit);
    let mut written = TempSets::below(code, rows, limit);
    let mut lost = TempSets::below(code, rows, limit);
    let mut reached = vec![false; count];
    let mut queued = vec![false; count];
    let mut pending = std::collections::VecDeque::from([0_usize]);
    reached[0] = true;
    queued[0] = true;
    let mut held = layout.scratch();
    let mut dropped = layout.scratch();
    while let Some(start) = pending.pop_front() {
        queued[start] = false;
        held.copy_from_slice(written.row(row_of[start]));
        dropped.copy_from_slice(lost.row(row_of[start]));
        let mut index = start;
        loop {
            let effects = &graph.effects[index];
            for (first, end) in effects.reads.iter() {
                if let Some(reg) = layout.first_in(&dropped, first, end) {
                    return Err(error(
                        code,
                        Some(instructions[index].pc),
                        "live",
                        format!("r{reg} is read after it may have been above the live top"),
                    ));
                }
            }
            // A collection during this instruction clears every slot from its live top up,
            // and a callee frame overwrites everything from its header up.
            let from = effects
                .header
                .map_or(tops[index], |(header, _)| header.min(tops[index]));
            layout.union_from(&mut dropped, &held, from);
            let mut fall_through = None;
            for &edge in graph.edges(index) {
                let kill = graph.written(index, edge);
                if edge.to == index + 1 && !leader[edge.to] {
                    // The next instruction's only predecessor: continue the block in place.
                    fall_through = Some(kill);
                    continue;
                }
                let row = row_of[edge.to];
                let grew = layout.join_edge(
                    (written.row_mut(row), lost.row_mut(row)),
                    &held,
                    &dropped,
                    &kill,
                );
                if (grew || !reached[edge.to]) && !queued[edge.to] {
                    queued[edge.to] = true;
                    pending.push_back(edge.to);
                }
                reached[edge.to] = true;
            }
            let Some(kill) = fall_through else {
                break;
            };
            for (first, end) in kill.iter() {
                layout.insert(&mut held, first, end);
                layout.remove(&mut dropped, first, end);
            }
            index += 1;
        }
    }
    Ok(())
}
