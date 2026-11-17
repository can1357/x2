//! Structural pattern matching with deferred captures and per-case failure edges.

mod literal;
mod validate;

use abi::{BranchSense, Op};
use frontend::ast::{
    CmpOp, ExprId, List, Name, Operator, Pattern, PatternId, Singleton, Stmt, StmtId,
};

use crate::code::{ClassPattern, Constant, Int};
use crate::desc::ExprDesc;
use crate::driver::Compiler;
use crate::names::Access;
use crate::operand::{Count, Label, Reg};
use crate::{expr, stmt};

use self::validate::{Irrefutable, captures, validate};

#[derive(Clone, Copy)]
struct Capture {
    name: Name,
    value: Reg,
}

/// Lowers every case of a `match`, evaluating its subject exactly once.
pub fn match_stmt(cx: &mut Compiler<'_>, id: StmtId) {
    let ast = cx.ast;
    let Stmt::Match { subject, cases } = ast[id] else {
        unreachable!("match_stmt receives match")
    };
    for (index, case) in ast[cases].iter().enumerate() {
        let irrefutable = if case.guard.is_some() || index + 1 == ast[cases].len() {
            Irrefutable::Allowed
        } else {
            Irrefutable::Forbidden
        };
        if !validate(cx, case.pattern, irrefutable) {
            return;
        }
    }
    let mark = cx.regs().top();
    // A subject that needs no instruction (a local) still starts its line, as CPython's
    // `LOAD_FAST` does.
    let location = cx.set_location(ast.span(subject));
    cx.emit().line_nop();
    let subject = expr::expr(cx, subject);
    cx.restore_location(location);
    let subject = cx.pin(subject);
    let subject = if let ExprDesc::Slot(slot) = subject
        && ast[cases]
            .iter()
            .any(|case| captures_slot(cx, case.pattern, slot))
    {
        // Binding a capture before a failed guard must not change the subject
        // inspected by the next case.
        ExprDesc::Temp(cx.materialize_next_reg(subject))
    } else {
        cx.materialize_any_reg(subject)
    };
    let end = cx.label();
    let mut bindings = Vec::new();
    for (index, case) in ast[cases].iter().enumerate() {
        let fail = cx.label();
        let scratch = cx.regs().top();
        // The pattern's line starts even when it tests nothing (`case _:`, CPython's `NOP`),
        // and its captures are stored there.
        let location = cx.set_location(ast.span(case.pattern));
        cx.emit().line_nop();
        lower(cx, case.pattern, subject.reg(), fail, &mut bindings);
        #[expect(
            clippy::iter_with_drain,
            reason = "retain the bindings allocation for subsequent cases"
        )]
        for capture in bindings.drain(..) {
            cx.store_name(capture.name, ExprDesc::Slot(capture.value));
        }
        cx.restore_location(location);
        cx.regs().release_to(scratch);
        if let Some(guard) = case.guard {
            expr::branch(cx, guard, BranchSense::IfFalse, fail);
        }
        stmt::body(cx, case.body);
        if index + 1 != ast[cases].len() {
            // CPython's jump out of a case has no line of its own.
            let previous = cx.emit().last_location();
            let location = cx.emit().set_location(previous);
            cx.jump(end);
            cx.emit().set_location(location);
        }
        cx.bind(fail);
    }
    cx.regs().release_to(mark);
    cx.bind(end);
}

fn lower(
    cx: &mut Compiler<'_>,
    id: PatternId,
    subject: Reg,
    fail: Label,
    bindings: &mut Vec<Capture>,
) {
    let ast = cx.ast;
    let location = cx.set_location(ast.span(id));
    match ast[id] {
        Pattern::MatchValue { value } => {
            let value = expr::expr(cx, value);
            cx.branch_compare(
                CmpOp::Eq,
                ExprDesc::Slot(subject),
                value,
                BranchSense::IfFalse,
                fail,
            );
        }
        Pattern::MatchSingleton { value } => {
            let value = match value {
                Singleton::None => ExprDesc::None,
                Singleton::True => ExprDesc::Bool(true),
                Singleton::False => ExprDesc::Bool(false),
            };
            cx.branch_compare(
                CmpOp::Is,
                ExprDesc::Slot(subject),
                value,
                BranchSense::IfFalse,
                fail,
            );
        }
        Pattern::MatchAs { pattern, name } => {
            if let Some(pattern) = pattern {
                lower(cx, pattern, subject, fail, bindings);
            }
            capture(bindings, name, subject);
        }
        Pattern::MatchStar { name } => capture(bindings, name, subject),
        Pattern::MatchOr { patterns } => alternatives(cx, patterns, subject, fail, bindings),
        Pattern::MatchSequence { patterns } => sequence(cx, patterns, subject, fail, bindings),
        Pattern::MatchMapping {
            keys,
            patterns,
            rest,
        } => mapping(cx, keys, patterns, rest, subject, fail, bindings),
        Pattern::MatchClass {
            cls,
            patterns,
            kwd_attrs,
            kwd_patterns,
        } => {
            class(
                cx,
                cls,
                patterns,
                kwd_attrs,
                kwd_patterns,
                subject,
                fail,
                bindings,
            );
        }
    }
    cx.restore_location(location);
}

fn captures_slot(cx: &Compiler<'_>, id: PatternId, slot: Reg) -> bool {
    let ast = cx.ast;
    let aliases = |name| matches!(cx.resolve(name).access, Access::Fast(reg) if reg == slot);
    match ast[id] {
        Pattern::MatchAs { pattern, name } => {
            name.is_some_and(aliases)
                || pattern.is_some_and(|pattern| captures_slot(cx, pattern, slot))
        }
        Pattern::MatchStar { name } => name.is_some_and(aliases),
        Pattern::MatchSequence { patterns } | Pattern::MatchOr { patterns } => ast[patterns]
            .iter()
            .any(|&pattern| captures_slot(cx, pattern, slot)),
        Pattern::MatchMapping { patterns, rest, .. } => {
            rest.is_some_and(aliases)
                || ast[patterns]
                    .iter()
                    .any(|&pattern| captures_slot(cx, pattern, slot))
        }
        Pattern::MatchClass {
            patterns,
            kwd_patterns,
            ..
        } => ast[patterns]
            .iter()
            .chain(&ast[kwd_patterns])
            .any(|&pattern| captures_slot(cx, pattern, slot)),
        Pattern::MatchValue { .. } | Pattern::MatchSingleton { .. } => false,
    }
}

fn capture(bindings: &mut Vec<Capture>, name: Option<Name>, value: Reg) {
    if let Some(name) = name {
        bindings.push(Capture { name, value });
    }
}

fn alternatives(
    cx: &mut Compiler<'_>,
    patterns: List<PatternId>,
    subject: Reg,
    fail: Label,
    bindings: &mut Vec<Capture>,
) {
    let ast = cx.ast;
    let names = captures(ast, ast[patterns][0]);
    let common = cx.regs().reserve(names.len() as u32);
    let mark = cx.regs().top();
    let success = cx.label();
    let mut alternative = Vec::with_capacity(names.len());
    for (index, &pattern) in ast[patterns].iter().enumerate() {
        let last = index + 1 == ast[patterns].len();
        let next = if last { fail } else { cx.label() };
        alternative.clear();
        lower(cx, pattern, subject, next, &mut alternative);
        for (index, name) in names.iter().enumerate() {
            let value = alternative
                .iter()
                .find(|capture| capture.name == *name)
                .expect("validated OR bindings")
                .value;
            cx.materialize_reg(ExprDesc::Slot(value), common.offset(index as u32));
        }
        cx.regs().release_to(mark);
        if !last {
            cx.jump(success);
            cx.bind(next);
        }
    }
    cx.bind(success);
    bindings.extend(names.into_iter().enumerate().map(|(index, name)| Capture {
        name,
        value: common.offset(index as u32),
    }));
}

fn sequence(
    cx: &mut Compiler<'_>,
    patterns: List<PatternId>,
    subject: Reg,
    fail: Label,
    bindings: &mut Vec<Capture>,
) {
    let ast = cx.ast;
    let count = ast[patterns].len() as u32;
    let star = ast[patterns]
        .iter()
        .position(|&pattern| matches!(ast[pattern], Pattern::MatchStar { .. }));
    if star.is_some() && count == 1 {
        // `[*_]`, `[*rest]`: any sequence matches, so CPython asks for no length.
        let scratch = cx.regs().alloc();
        cx.emit().ad(Op::MATCH_SEQUENCE, scratch, subject);
        cx.branch_truth(ExprDesc::Slot(scratch), BranchSense::IfFalse, fail);
        cx.regs().free(scratch);
    } else {
        let length = if star.is_some() { count - 1 } else { count };
        check_container(
            cx,
            Op::MATCH_SEQUENCE,
            subject,
            length,
            if star.is_some() {
                CmpOp::GtE
            } else {
                CmpOp::Eq
            },
            fail,
        );
    }
    // CPython's `codegen_pattern_sequence`: only wildcards need no items at all, and a `*_`
    // reads the other items by index (`len(subject) - k` after the star) instead of unpacking.
    let wildcard = |pattern: PatternId| {
        matches!(
            ast[pattern],
            Pattern::MatchAs {
                pattern: None,
                name: None
            } | Pattern::MatchStar { name: None }
        )
    };
    if ast[patterns].iter().all(|&pattern| wildcard(pattern)) {
        return;
    }
    let values = cx.regs().reserve(count);
    if let Some(star) = star
        && wildcard(ast[patterns][star])
    {
        for (index, &pattern) in ast[patterns].iter().enumerate() {
            if wildcard(pattern) {
                continue;
            }
            let key = if index < star {
                cx.constant(Constant::Int(Int::Small(index as i64)))
            } else {
                let length = cx.regs().alloc();
                cx.emit().ad(Op::GET_LEN, length, subject);
                let back = (count as usize - index) as i64;
                let back = cx.constant(Constant::Int(Int::Small(back)));
                cx.binary(Operator::Sub, ExprDesc::Temp(length), back)
            };
            let item = cx.get_item(ExprDesc::Slot(subject), key);
            cx.materialize_reg(item, values.offset(index as u32));
            lower(cx, pattern, values.offset(index as u32), fail, bindings);
        }
        return;
    }
    if let Some(star) = star {
        let before = star as u32;
        cx.emit().abcx(
            Op::UNPACK_EX,
            values,
            subject,
            Count(before),
            Count(count - before - 1),
        );
    } else {
        cx.emit().abc(Op::UNPACK, values, subject, Count(count));
    }
    for (index, &pattern) in ast[patterns].iter().enumerate() {
        lower(cx, pattern, values.offset(index as u32), fail, bindings);
    }
}

fn check_container(
    cx: &mut Compiler<'_>,
    op: Op,
    subject: Reg,
    length: u32,
    comparison: CmpOp,
    fail: Label,
) {
    let scratch = cx.regs().alloc();
    cx.emit().ad(op, scratch, subject);
    cx.branch_truth(ExprDesc::Slot(scratch), BranchSense::IfFalse, fail);
    cx.emit().ad(Op::GET_LEN, scratch, subject);
    let length = cx.constant(Constant::Int(Int::Small(i64::from(length))));
    cx.branch_compare(
        comparison,
        ExprDesc::Slot(scratch),
        length,
        BranchSense::IfFalse,
        fail,
    );
    cx.regs().free(scratch);
}

fn mapping(
    cx: &mut Compiler<'_>,
    keys: List<ExprId>,
    patterns: List<PatternId>,
    rest: Option<Name>,
    subject: Reg,
    fail: Label,
    bindings: &mut Vec<Capture>,
) {
    let ast = cx.ast;
    let count = ast[keys].len() as u32;
    if count == 0 {
        let matched = cx.regs().alloc();
        cx.emit().ad(Op::MATCH_MAPPING, matched, subject);
        cx.branch_truth(ExprDesc::Temp(matched), BranchSense::IfFalse, fail);
        if let Some(name) = rest {
            let result = cx.regs().alloc();
            copy_mapping(cx, result, subject);
            capture(bindings, Some(name), result);
        }
        return;
    }
    check_container(cx, Op::MATCH_MAPPING, subject, count, CmpOp::GtE, fail);
    let keys = expr::tuple_of(cx, keys);
    let keys = cx.materialize_next_reg(keys);
    let matched = cx.regs().alloc();
    cx.emit().abc(Op::MATCH_KEYS, matched, subject, keys);
    branch_none(cx, matched, fail);
    let values = cx.regs().reserve(count);
    if count != 0 {
        cx.emit().abc(Op::UNPACK, values, matched, Count(count));
    }
    for (index, &pattern) in ast[patterns].iter().enumerate() {
        lower(cx, pattern, values.offset(index as u32), fail, bindings);
    }
    if let Some(name) = rest {
        let result = cx.regs().alloc();
        copy_mapping(cx, result, subject);
        for index in 0..count {
            let index = cx.constant(Constant::Int(Int::Small(i64::from(index))));
            let key = cx.get_item(ExprDesc::Slot(keys), index);
            cx.delete_item(ExprDesc::Slot(result), key);
        }
        capture(bindings, Some(name), result);
    }
}

fn copy_mapping(cx: &mut Compiler<'_>, result: Reg, subject: Reg) {
    cx.emit().abc(Op::BUILD_DICT, result, result, Count(0));
    cx.emit().ad(Op::DICT_UPDATE, result, subject);
}

fn class(
    cx: &mut Compiler<'_>,
    cls: ExprId,
    patterns: List<PatternId>,
    attrs: List<Name>,
    keywords: List<PatternId>,
    subject: Reg,
    fail: Label,
    bindings: &mut Vec<Capture>,
) {
    let ast = cx.ast;
    let class = expr::expr(cx, cls);
    let class = cx.materialize_any_reg(class);
    cx.release(class);
    let matched = cx.regs().alloc();
    let keywords_spec = ast[attrs]
        .iter()
        .map(|&name| cx.emit().name(&ast[name]))
        .collect();
    let spec = cx.emit().constant(Constant::ClassPattern(ClassPattern {
        positional: ast[patterns].len() as u32,
        keywords: keywords_spec,
    }));
    cx.emit()
        .abcx(Op::MATCH_CLASS, matched, subject, class.reg(), spec);
    branch_none(cx, matched, fail);
    let count = (ast[patterns].len() + ast[keywords].len()) as u32;
    if count != 0 {
        let values = cx.regs().reserve(count);
        cx.emit().abc(Op::UNPACK, values, matched, Count(count));
        for (index, &pattern) in ast[patterns].iter().chain(&ast[keywords]).enumerate() {
            lower(cx, pattern, values.offset(index as u32), fail, bindings);
        }
    }
}

fn branch_none(cx: &mut Compiler<'_>, value: Reg, fail: Label) {
    cx.branch_compare(
        CmpOp::Is,
        ExprDesc::Slot(value),
        ExprDesc::None,
        BranchSense::IfTrue,
        fail,
    );
}
