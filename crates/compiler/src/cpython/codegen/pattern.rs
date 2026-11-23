//! Structural pattern matching (PEP 634): `codegen_match` and the `codegen_pattern_*`
//! functions of `Python/codegen.c`, with `fold_const_match_patterns` of
//! `Python/ast_preprocess.c`.

use frontend::ast::{
    CmpOp, Expr, ExprId, List, MatchCase, Name, Operator, Pattern, PatternId, Singleton, UnaryOp,
};

use super::{Codegen, R};
use crate::code::Int;
use crate::cpython::opcode::Opcode;
use crate::cpython::seq::{Label, Loc};
use crate::cpython::{Const, UnaryKind};

/// `pattern_context`.
#[derive(Default)]
struct PatternContext {
    /// `stores`: the names captured so far, in stack order.
    stores: Vec<Name>,
    /// `allow_irrefutable`: whether an irrefutable pattern may appear here.
    allow_irrefutable: bool,
    /// `fail_pop`: jumping to `fail_pop[i]` pops `i` items and fails.
    fail_pop: Vec<Label>,
    /// `on_top`: the items above the subject that stay on top of the captures.
    on_top: usize,
}

/// `WILDCARD_CHECK`.
const fn is_wildcard(pattern: Pattern) -> bool {
    matches!(
        pattern,
        Pattern::MatchAs {
            pattern: None,
            name: None
        }
    )
}

/// `WILDCARD_STAR_CHECK`.
const fn is_wildcard_star(pattern: Pattern) -> bool {
    matches!(pattern, Pattern::MatchStar { name: None })
}

/// Python equality of two constants for the duplicate-key check of a mapping pattern
/// (`PySet_Contains`): numbers compare by value across `bool`, `int`, `float` and `complex`.
fn py_equal(a: &Const, b: &Const) -> bool {
    /// The value of a real number constant, when exactly representable.
    fn real(value: &Const) -> Option<f64> {
        match value {
            Const::Bool(value) => Some(f64::from(u8::from(*value))),
            Const::Int(Int::Small(value)) => Some(*value as f64),
            Const::Float(bits) => Some(f64::from_bits(*bits)),
            Const::Complex { real, imag } if f64::from_bits(*imag) == 0.0 => {
                Some(f64::from_bits(*real))
            }
            _ => None,
        }
    }
    match (a, b) {
        (Const::Int(x), Const::Int(y)) => x == y,
        (Const::Complex { .. }, Const::Complex { .. }) => {
            let (Const::Complex { real: ar, imag: ai }, Const::Complex { real: br, imag: bi }) =
                (a, b)
            else {
                unreachable!("complex constants")
            };
            f64::from_bits(*ar) == f64::from_bits(*br) && f64::from_bits(*ai) == f64::from_bits(*bi)
        }
        _ => match (real(a), real(b)) {
            (Some(x), Some(y)) => x == y,
            (None, None) => a == b,
            _ => false,
        },
    }
}

/// A short `repr` of a constant for error messages.
fn const_repr(value: &Const) -> String {
    match value {
        Const::None => "None".into(),
        Const::Bool(value) => if *value { "True" } else { "False" }.into(),
        Const::Int(Int::Small(value)) => value.to_string(),
        Const::Float(bits) => format!("{:?}", f64::from_bits(*bits)),
        Const::Str(text) => match text.as_py_str().as_str() {
            Some(text) if !text.contains(['\'', '\\']) && text.chars().all(|c| !c.is_control()) => {
                format!("'{text}'")
            }
            _ => "...".into(),
        },
        _ => "...".into(),
    }
}

impl Codegen<'_> {
    /// `codegen_match`.
    pub(super) fn match_(&mut self, subject: ExprId, cases: List<MatchCase>) -> R {
        let ast = self.ast;
        let mut pc = PatternContext::default();
        self.visit_expr(subject)?;
        let end = self.new_label();
        let cases = &ast[cases];
        let ncases = cases.len();
        debug_assert!(ncases > 0);
        let last = cases[ncases - 1];
        let has_default = is_wildcard(ast[last.pattern]) && ncases > 1;
        let ncompiled = ncases - usize::from(has_default);
        for (i, case) in cases[..ncompiled].iter().enumerate() {
            let ploc = self.ploc(case.pattern);
            if i != ncompiled - 1 {
                self.addop_i(Opcode::COPY, 1, ploc);
            }
            pc.stores.clear();
            pc.allow_irrefutable = case.guard.is_some() || i == ncases - 1;
            pc.fail_pop.clear();
            pc.on_top = 0;
            self.pattern(case.pattern, &mut pc)?;
            debug_assert_eq!(pc.on_top, 0);
            for &name in &pc.stores {
                self.nameop(ploc, &ast[name], frontend::ast::ExprContext::Store);
            }
            if let Some(guard) = case.guard {
                self.ensure_fail_pop(&mut pc, 0);
                self.jump_if(guard, pc.fail_pop[0], false)?;
            }
            if i != ncompiled - 1 {
                self.addop(Opcode::POP_TOP, Loc::NEXT);
            }
            self.visit_stmts(case.body)?;
            self.addop_j(Opcode::JUMP, end, Loc::NONE);
            self.emit_and_reset_fail_pop(ploc, &mut pc);
        }
        if has_default {
            let ploc = self.ploc(last.pattern);
            if ncases == 1 {
                self.addop(Opcode::POP_TOP, ploc);
            } else {
                self.addop(Opcode::NOP, ploc);
            }
            if let Some(guard) = last.guard {
                self.jump_if(guard, end, false)?;
            }
            self.visit_stmts(last.body)?;
        }
        self.use_label(end);
        Ok(())
    }

    /// `LOC(p)` of a pattern.
    fn ploc(&self, p: PatternId) -> Loc {
        self.loc(self.ast.span(p))
    }

    /// `ensure_fail_pop`: room for failing with `n` items to pop.
    fn ensure_fail_pop(&mut self, pc: &mut PatternContext, n: usize) {
        while pc.fail_pop.len() < n + 1 {
            let label = self.new_label();
            pc.fail_pop.push(label);
        }
    }

    /// `jump_to_fail_pop`: `op` to the block popping what is on top and the captures.
    fn jump_to_fail_pop(&mut self, loc: Loc, pc: &mut PatternContext, op: Opcode) {
        let pops = pc.on_top + pc.stores.len();
        self.ensure_fail_pop(pc, pops);
        self.addop_j(op, pc.fail_pop[pops], loc);
    }

    /// `emit_and_reset_fail_pop`: the `POP_TOP` chain of the fail blocks.
    fn emit_and_reset_fail_pop(&mut self, loc: Loc, pc: &mut PatternContext) {
        let Some((&first, rest)) = pc.fail_pop.split_first() else {
            return;
        };
        for &label in rest.iter().rev() {
            self.use_label(label);
            self.addop(Opcode::POP_TOP, loc);
        }
        self.use_label(first);
        pc.fail_pop.clear();
    }

    /// `codegen_pattern_helper_rotate`: `ROT_N` as `SWAP`s.
    fn pattern_rotate(&mut self, loc: Loc, mut count: usize) {
        while count > 1 {
            self.addop_i(Opcode::SWAP, count as i32, loc);
            count -= 1;
        }
    }

    /// `codegen_pattern_helper_store_name`: keeps a capture under the items on top.
    fn pattern_store_name(&mut self, loc: Loc, name: Option<Name>, pc: &mut PatternContext) -> R {
        let Some(name) = name else {
            self.addop(Opcode::POP_TOP, loc);
            return Ok(());
        };
        if pc.stores.contains(&name) {
            return Err(Self::error(
                loc,
                format!(
                    "multiple assignments to name '{}' in pattern",
                    &self.ast[name]
                ),
            ));
        }
        self.pattern_rotate(loc, pc.on_top + pc.stores.len() + 1);
        pc.stores.push(name);
        Ok(())
    }

    /// `codegen_pattern_unpack_helper`.
    fn pattern_unpack_helper(&mut self, loc: Loc, patterns: &[PatternId]) -> R {
        let ast = self.ast;
        let n = patterns.len();
        let mut seen_star = false;
        for (i, &pattern) in patterns.iter().enumerate() {
            if matches!(ast[pattern], Pattern::MatchStar { .. }) {
                if seen_star {
                    return Err(Self::error(
                        loc,
                        "multiple starred expressions in sequence pattern",
                    ));
                }
                if i >= 1 << 8 || n - i > (i32::MAX >> 8) as usize {
                    return Err(Self::error(
                        loc,
                        "too many expressions in star-unpacking sequence pattern",
                    ));
                }
                self.addop_i(Opcode::UNPACK_EX, (i + ((n - i - 1) << 8)) as i32, loc);
                seen_star = true;
            }
        }
        if !seen_star {
            self.addop_i(Opcode::UNPACK_SEQUENCE, n as i32, loc);
        }
        Ok(())
    }

    /// `pattern_helper_sequence_unpack`.
    fn pattern_sequence_unpack(
        &mut self,
        loc: Loc,
        patterns: &[PatternId],
        pc: &mut PatternContext,
    ) -> R {
        self.pattern_unpack_helper(loc, patterns)?;
        pc.on_top += patterns.len();
        for &pattern in patterns {
            pc.on_top -= 1;
            self.pattern_subpattern(pattern, pc)?;
        }
        Ok(())
    }

    /// `pattern_helper_sequence_subscr`: subscripts instead of unpacking, for a starred
    /// wildcard.
    fn pattern_sequence_subscr(
        &mut self,
        loc: Loc,
        patterns: &[PatternId],
        star: usize,
        pc: &mut PatternContext,
    ) -> R {
        let ast = self.ast;
        pc.on_top += 1;
        let size = patterns.len();
        for (i, &pattern) in patterns.iter().enumerate() {
            if is_wildcard(ast[pattern]) {
                continue;
            }
            if i == star {
                debug_assert!(is_wildcard_star(ast[pattern]));
                continue;
            }
            self.addop_i(Opcode::COPY, 1, loc);
            if i < star {
                self.load_const(Const::Int(Int::Small(i as i64)), loc);
            } else {
                self.addop(Opcode::GET_LEN, loc);
                self.load_const(Const::Int(Int::Small((size - i) as i64)), loc);
                self.addop_binary(loc, Operator::Sub, false);
            }
            self.addop_i(Opcode::BINARY_OP, super::oparg::NB_SUBSCR, loc);
            self.pattern_subpattern(pattern, pc)?;
        }
        pc.on_top -= 1;
        self.addop(Opcode::POP_TOP, loc);
        Ok(())
    }

    /// `codegen_pattern_subpattern`: a pattern where irrefutable ones are fine.
    fn pattern_subpattern(&mut self, p: PatternId, pc: &mut PatternContext) -> R {
        let allow_irrefutable = pc.allow_irrefutable;
        pc.allow_irrefutable = true;
        self.pattern(p, pc)?;
        pc.allow_irrefutable = allow_irrefutable;
        Ok(())
    }

    /// `codegen_pattern`.
    fn pattern(&mut self, p: PatternId, pc: &mut PatternContext) -> R {
        let ast = self.ast;
        let loc = self.ploc(p);
        match ast[p] {
            Pattern::MatchValue { value } => {
                if !self.is_match_value(value) {
                    return Err(Self::error(
                        loc,
                        "patterns may only match literals and attribute lookups",
                    ));
                }
                self.visit_match_value(value)?;
                self.addcompare(loc, CmpOp::Eq);
                self.addop(Opcode::TO_BOOL, loc);
                self.jump_to_fail_pop(loc, pc, Opcode::POP_JUMP_IF_FALSE);
            }
            Pattern::MatchSingleton { value } => {
                let value = match value {
                    Singleton::None => Const::None,
                    Singleton::True => Const::Bool(true),
                    Singleton::False => Const::Bool(false),
                };
                self.load_const(value, loc);
                self.addcompare(loc, CmpOp::Is);
                self.jump_to_fail_pop(loc, pc, Opcode::POP_JUMP_IF_FALSE);
            }
            Pattern::MatchSequence { patterns } => self.pattern_sequence(loc, patterns, pc)?,
            Pattern::MatchMapping {
                keys,
                patterns,
                rest,
            } => self.pattern_mapping(loc, keys, patterns, rest, pc)?,
            Pattern::MatchClass {
                cls,
                patterns,
                kwd_attrs,
                kwd_patterns,
            } => self.pattern_class(loc, cls, patterns, kwd_attrs, kwd_patterns, pc)?,
            Pattern::MatchStar { name } => self.pattern_store_name(loc, name, pc)?,
            Pattern::MatchAs { pattern, name } => match pattern {
                None => {
                    if !pc.allow_irrefutable {
                        let message = match name {
                            Some(name) => format!(
                                "name capture '{}' makes remaining patterns unreachable",
                                &ast[name]
                            ),
                            None => "wildcard makes remaining patterns unreachable".to_owned(),
                        };
                        return Err(Self::error(loc, message));
                    }
                    self.pattern_store_name(loc, name, pc)?;
                }
                Some(pattern) => {
                    pc.on_top += 1;
                    self.addop_i(Opcode::COPY, 1, loc);
                    self.pattern(pattern, pc)?;
                    pc.on_top -= 1;
                    self.pattern_store_name(loc, name, pc)?;
                }
            },
            Pattern::MatchOr { patterns } => self.pattern_or(loc, patterns, pc)?,
        }
        Ok(())
    }

    /// `fold_const_match_patterns` of `ast_preprocess.c`: the constant a value pattern's
    /// expression folds to (`-1`, `1+2j`), if any.
    fn match_value_const(&mut self, e: ExprId) -> Option<Const> {
        let ast = self.ast;
        match ast[e] {
            Expr::Constant { value, .. } => Some(self.constant(value)),
            Expr::UnaryOp {
                op: op @ (UnaryOp::USub | UnaryOp::UAdd),
                operand,
            } => {
                let Expr::Constant { value, .. } = ast[operand] else {
                    return None;
                };
                let operand = self.constant(value);
                let kind = if op == UnaryOp::USub {
                    UnaryKind::Negative
                } else {
                    UnaryKind::Positive
                };
                self.fold.unary(kind, &operand)
            }
            Expr::BinOp {
                left,
                op: op @ (Operator::Add | Operator::Sub),
                right,
            } => {
                let Expr::Constant { value, .. } = ast[right] else {
                    return None;
                };
                let left = self.match_value_const(left)?;
                let right = self.constant(value);
                let nb_op = if op == Operator::Add { 0 } else { 10 };
                self.fold.binary(nb_op, &left, &right)
            }
            _ => None,
        }
    }

    /// `MATCH_VALUE_EXPR` after folding: a constant or an attribute lookup.
    fn is_match_value(&mut self, e: ExprId) -> bool {
        matches!(self.ast[e], Expr::Attribute { .. }) || self.match_value_const(e).is_some()
    }

    /// Loads a value pattern's (possibly folded) expression.
    fn visit_match_value(&mut self, e: ExprId) -> R {
        match self.match_value_const(e) {
            Some(value) => {
                let loc = self.eloc(e);
                self.load_const(value, loc);
                Ok(())
            }
            None => self.visit_expr(e),
        }
    }

    /// `codegen_pattern_sequence`.
    fn pattern_sequence(
        &mut self,
        loc: Loc,
        patterns: List<PatternId>,
        pc: &mut PatternContext,
    ) -> R {
        let ast = self.ast;
        let patterns = &ast[patterns];
        let size = patterns.len();
        let mut star = None;
        let mut only_wildcard = true;
        let mut star_wildcard = false;
        for (i, &pattern) in patterns.iter().enumerate() {
            if matches!(ast[pattern], Pattern::MatchStar { .. }) {
                if star.is_some() {
                    return Err(Self::error(
                        loc,
                        "multiple starred names in sequence pattern",
                    ));
                }
                star_wildcard = is_wildcard_star(ast[pattern]);
                only_wildcard &= star_wildcard;
                star = Some(i);
                continue;
            }
            only_wildcard &= is_wildcard(ast[pattern]);
        }
        pc.on_top += 1;
        self.addop(Opcode::MATCH_SEQUENCE, loc);
        self.jump_to_fail_pop(loc, pc, Opcode::POP_JUMP_IF_FALSE);
        match star {
            None => {
                self.addop(Opcode::GET_LEN, loc);
                self.load_const(Const::Int(Int::Small(size as i64)), loc);
                self.addcompare(loc, CmpOp::Eq);
                self.jump_to_fail_pop(loc, pc, Opcode::POP_JUMP_IF_FALSE);
            }
            Some(_) if size > 1 => {
                self.addop(Opcode::GET_LEN, loc);
                self.load_const(Const::Int(Int::Small(size as i64 - 1)), loc);
                self.addcompare(loc, CmpOp::GtE);
                self.jump_to_fail_pop(loc, pc, Opcode::POP_JUMP_IF_FALSE);
            }
            Some(_) => {}
        }
        pc.on_top -= 1;
        if only_wildcard {
            self.addop(Opcode::POP_TOP, loc);
        } else if star_wildcard {
            let star = star.expect("a starred wildcard has a position");
            self.pattern_sequence_subscr(loc, patterns, star, pc)?;
        } else {
            self.pattern_sequence_unpack(loc, patterns, pc)?;
        }
        Ok(())
    }

    /// `codegen_pattern_mapping`.
    fn pattern_mapping(
        &mut self,
        loc: Loc,
        keys: List<ExprId>,
        patterns: List<PatternId>,
        rest: Option<Name>,
        pc: &mut PatternContext,
    ) -> R {
        let ast = self.ast;
        let (keys, patterns) = (&ast[keys], &ast[patterns]);
        let size = keys.len();
        if size != patterns.len() {
            return Err(Self::error(
                loc,
                format!(
                    "keys ({size}) / patterns ({}) length mismatch in mapping pattern",
                    patterns.len()
                ),
            ));
        }
        pc.on_top += 1;
        self.addop(Opcode::MATCH_MAPPING, loc);
        self.jump_to_fail_pop(loc, pc, Opcode::POP_JUMP_IF_FALSE);
        if size == 0 && rest.is_none() {
            pc.on_top -= 1;
            self.addop(Opcode::POP_TOP, loc);
            return Ok(());
        }
        if size > 0 {
            self.addop(Opcode::GET_LEN, loc);
            self.load_const(Const::Int(Int::Small(size as i64)), loc);
            self.addcompare(loc, CmpOp::GtE);
            self.jump_to_fail_pop(loc, pc, Opcode::POP_JUMP_IF_FALSE);
        }
        // `codegen_pattern_mapping_key`: literal keys must be distinct.
        let mut seen: Vec<Const> = Vec::new();
        for &key in keys {
            if let Some(value) = self.match_value_const(key) {
                if seen.iter().any(|other| py_equal(other, &value)) {
                    return Err(Self::error(
                        loc,
                        format!(
                            "mapping pattern checks duplicate key ({})",
                            const_repr(&value)
                        ),
                    ));
                }
                seen.push(value);
            } else if !matches!(ast[key], Expr::Attribute { .. }) {
                return Err(Self::error(
                    loc,
                    "mapping pattern keys may only match literals and attribute lookups",
                ));
            }
            self.visit_match_value(key)?;
        }
        self.addop_i(Opcode::BUILD_TUPLE, size as i32, loc);
        self.addop(Opcode::MATCH_KEYS, loc);
        pc.on_top += 2;
        self.addop_i(Opcode::COPY, 1, loc);
        self.load_const(Const::None, loc);
        self.addop_i(Opcode::IS_OP, 1, loc);
        self.jump_to_fail_pop(loc, pc, Opcode::POP_JUMP_IF_FALSE);
        self.addop_i(Opcode::UNPACK_SEQUENCE, size as i32, loc);
        pc.on_top += size;
        pc.on_top -= 1;
        for &pattern in patterns {
            pc.on_top -= 1;
            self.pattern_subpattern(pattern, pc)?;
        }
        pc.on_top -= 2;
        if let Some(rest) = rest {
            self.addop_i(Opcode::BUILD_MAP, 0, loc);
            self.addop_i(Opcode::SWAP, 3, loc);
            self.addop_i(Opcode::DICT_UPDATE, 2, loc);
            self.addop_i(Opcode::UNPACK_SEQUENCE, size as i32, loc);
            let mut remaining = size;
            while remaining > 0 {
                self.addop_i(Opcode::COPY, 1 + remaining as i32, loc);
                remaining -= 1;
                self.addop_i(Opcode::SWAP, 2, loc);
                self.addop(Opcode::DELETE_SUBSCR, loc);
            }
            self.pattern_store_name(loc, Some(rest), pc)?;
        } else {
            self.addop(Opcode::POP_TOP, loc);
            self.addop(Opcode::POP_TOP, loc);
        }
        Ok(())
    }

    /// `codegen_pattern_class`.
    fn pattern_class(
        &mut self,
        loc: Loc,
        cls: ExprId,
        patterns: List<PatternId>,
        kwd_attrs: List<Name>,
        kwd_patterns: List<PatternId>,
        pc: &mut PatternContext,
    ) -> R {
        let ast = self.ast;
        let (patterns, kwd_attrs, kwd_patterns) =
            (&ast[patterns], &ast[kwd_attrs], &ast[kwd_patterns]);
        let (nargs, nattrs) = (patterns.len(), kwd_attrs.len());
        if nattrs != kwd_patterns.len() {
            return Err(Self::error(
                loc,
                format!(
                    "kwd_attrs ({nattrs}) / kwd_patterns ({}) length mismatch in class pattern",
                    kwd_patterns.len()
                ),
            ));
        }
        // `validate_kwd_attrs`.
        for (i, attr) in kwd_attrs.iter().enumerate() {
            if let Some(j) = kwd_attrs[i + 1..].iter().position(|other| other == attr) {
                return Err(Self::error(
                    self.ploc(kwd_patterns[i + 1 + j]),
                    format!("attribute name repeated in class pattern: {}", &ast[*attr]),
                ));
            }
        }
        self.visit_expr(cls)?;
        let names = kwd_attrs
            .iter()
            .map(|&attr| Const::str(&ast[attr]))
            .collect();
        self.load_const(Const::Tuple(names), loc);
        self.addop_i(Opcode::MATCH_CLASS, nargs as i32, loc);
        self.addop_i(Opcode::COPY, 1, loc);
        self.load_const(Const::None, loc);
        self.addop_i(Opcode::IS_OP, 1, loc);
        pc.on_top += 1;
        self.jump_to_fail_pop(loc, pc, Opcode::POP_JUMP_IF_FALSE);
        self.addop_i(Opcode::UNPACK_SEQUENCE, (nargs + nattrs) as i32, loc);
        pc.on_top += nargs + nattrs;
        pc.on_top -= 1;
        for &pattern in patterns.iter().chain(kwd_patterns) {
            pc.on_top -= 1;
            if is_wildcard(ast[pattern]) {
                self.addop(Opcode::POP_TOP, loc);
                continue;
            }
            self.pattern_subpattern(pattern, pc)?;
        }
        Ok(())
    }

    /// `codegen_pattern_or`.
    fn pattern_or(&mut self, loc: Loc, patterns: List<PatternId>, pc: &mut PatternContext) -> R {
        let ast = self.ast;
        let end = self.new_label();
        let patterns = &ast[patterns];
        let size = patterns.len();
        debug_assert!(size > 1);
        let old_stores = std::mem::take(&mut pc.stores);
        let old_fail_pop = std::mem::take(&mut pc.fail_pop);
        let old_on_top = pc.on_top;
        let old_allow_irrefutable = pc.allow_irrefutable;
        let mut control: Option<Vec<Name>> = None;
        for (i, &alt) in patterns.iter().enumerate() {
            let alt_loc = self.ploc(alt);
            pc.stores = Vec::new();
            pc.allow_irrefutable = i == size - 1 && old_allow_irrefutable;
            pc.fail_pop = Vec::new();
            pc.on_top = 0;
            self.addop_i(Opcode::COPY, 1, alt_loc);
            self.pattern(alt, pc)?;
            let nstores = pc.stores.len();
            match &control {
                None => control = Some(pc.stores.clone()),
                Some(control) if nstores != control.len() => {
                    return Err(Self::error(
                        loc,
                        "alternative patterns bind different names",
                    ));
                }
                Some(control) => {
                    let mut icontrol = nstores;
                    while icontrol > 0 {
                        icontrol -= 1;
                        let name = control[icontrol];
                        let Some(istores) = pc.stores.iter().position(|&n| n == name) else {
                            return Err(Self::error(
                                loc,
                                "alternative patterns bind different names",
                            ));
                        };
                        if icontrol != istores {
                            debug_assert!(istores < icontrol);
                            let rotations = istores + 1;
                            let rotated: Vec<Name> = pc.stores.drain(..rotations).collect();
                            let at = icontrol - istores;
                            pc.stores.splice(at..at, rotated);
                            for _ in 0..rotations {
                                self.pattern_rotate(alt_loc, icontrol + 1);
                            }
                        }
                    }
                }
            }
            self.addop_j(Opcode::JUMP, end, alt_loc);
            self.emit_and_reset_fail_pop(alt_loc, pc);
        }
        pc.stores = old_stores;
        pc.fail_pop = old_fail_pop;
        pc.on_top = old_on_top;
        pc.allow_irrefutable = old_allow_irrefutable;
        self.addop(Opcode::POP_TOP, loc);
        self.jump_to_fail_pop(loc, pc, Opcode::JUMP);
        self.use_label(end);
        let control = control.expect("an or-pattern has alternatives");
        let nrots = control.len() + 1 + pc.on_top + pc.stores.len();
        for &name in &control {
            self.pattern_rotate(loc, nrots);
            if pc.stores.contains(&name) {
                return Err(Self::error(
                    loc,
                    format!("multiple assignments to name '{}' in pattern", &ast[name]),
                ));
            }
            pc.stores.push(name);
        }
        self.addop(Opcode::POP_TOP, loc);
        Ok(())
    }
}
