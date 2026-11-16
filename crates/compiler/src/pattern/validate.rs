//! Compile-time pattern restrictions and capture order.

use std::mem;

use frontend::ast::{Ast, Expr, Name, Pattern, PatternId};

use crate::driver::Compiler;

use super::literal::{equal, literal, repr};

#[derive(Clone, Copy)]
/// Whether the current position may consume every remaining subject.
pub(super) enum Irrefutable {
    /// A guarded case, last case, or nested subpattern.
    Allowed,
    /// A non-final case or non-final OR alternative.
    Forbidden,
}

/// Checks restrictions before emitting any part of the match statement.
pub(super) fn validate(
    cx: &mut Compiler<'_>,
    pattern: PatternId,
    irrefutable: Irrefutable,
) -> bool {
    collect(cx, pattern, irrefutable, &mut Vec::new())
}

fn collect(
    cx: &mut Compiler<'_>,
    id: PatternId,
    irrefutable: Irrefutable,
    names: &mut Vec<Name>,
) -> bool {
    let ast = cx.ast;
    match ast[id] {
        Pattern::MatchValue { value } => {
            if !matches!(ast[value], Expr::Attribute { .. }) && literal(ast, value).is_none() {
                cx.fail(
                    ast.span(id),
                    "patterns may only match literals and attribute lookups",
                );
                return false;
            }
        }
        Pattern::MatchSingleton { .. } => {}
        Pattern::MatchStar { name } => return add(cx, id, name, names),
        Pattern::MatchAs { pattern, name } => {
            if let Some(pattern) = pattern {
                if !collect(cx, pattern, irrefutable, names) {
                    return false;
                }
            } else if matches!(irrefutable, Irrefutable::Forbidden) {
                let message = name.map_or_else(
                    || "wildcard makes remaining patterns unreachable".to_owned(),
                    |name| {
                        format!(
                            "name capture '{}' makes remaining patterns unreachable",
                            &ast[name]
                        )
                    },
                );
                cx.fail(ast.span(id), &message);
                return false;
            }
            return add(cx, id, name, names);
        }
        Pattern::MatchOr { patterns } => {
            let mut first = Vec::new();
            let mut alternative = Vec::new();
            for (index, &pattern) in ast[patterns].iter().enumerate() {
                alternative.clear();
                let mode = if index + 1 == ast[patterns].len() {
                    irrefutable
                } else {
                    Irrefutable::Forbidden
                };
                if !collect(cx, pattern, mode, &mut alternative) {
                    return false;
                }
                if index == 0 {
                    mem::swap(&mut first, &mut alternative);
                } else if first.len() != alternative.len()
                    || first.iter().any(|name| !alternative.contains(name))
                {
                    cx.fail(ast.span(id), "alternative patterns bind different names");
                    return false;
                }
            }
            for name in first {
                if !add(cx, id, Some(name), names) {
                    return false;
                }
            }
        }
        Pattern::MatchSequence { patterns } => {
            let stars = ast[patterns]
                .iter()
                .filter(|&&pattern| matches!(ast[pattern], Pattern::MatchStar { .. }))
                .count();
            if stars > 1 {
                cx.fail(ast.span(id), "multiple starred names in sequence pattern");
                return false;
            }
            for &pattern in &ast[patterns] {
                if !collect(cx, pattern, Irrefutable::Allowed, names) {
                    return false;
                }
            }
        }
        Pattern::MatchMapping {
            keys,
            patterns,
            rest,
        } => {
            let mut constants = Vec::new();
            for &key in &ast[keys] {
                if let Some(value) = literal(ast, key) {
                    if constants.iter().any(|previous| equal(previous, &value)) {
                        cx.fail(
                            ast.span(id),
                            &format!("mapping pattern checks duplicate key ({})", repr(&value)),
                        );
                        return false;
                    }
                    constants.push(value);
                } else if !matches!(ast[key], Expr::Attribute { .. }) {
                    cx.fail(
                        ast.span(key),
                        "mapping pattern keys may only match literals and attribute lookups",
                    );
                    return false;
                }
            }
            for &pattern in &ast[patterns] {
                if !collect(cx, pattern, Irrefutable::Allowed, names) {
                    return false;
                }
            }
            return add(cx, id, rest, names);
        }
        Pattern::MatchClass {
            patterns,
            kwd_attrs,
            kwd_patterns,
            ..
        } => {
            for (index, &attr) in ast[kwd_attrs].iter().enumerate() {
                if ast[kwd_attrs][..index].contains(&attr) {
                    let pattern = ast[kwd_patterns][index];
                    cx.fail(
                        ast.span(pattern),
                        &format!("attribute name repeated in class pattern: {}", &ast[attr]),
                    );
                    return false;
                }
            }
            for &pattern in ast[patterns].iter().chain(&ast[kwd_patterns]) {
                if !collect(cx, pattern, Irrefutable::Allowed, names) {
                    return false;
                }
            }
        }
    }
    true
}

fn add(
    cx: &mut Compiler<'_>,
    pattern: PatternId,
    name: Option<Name>,
    names: &mut Vec<Name>,
) -> bool {
    if let Some(name) = name {
        if names.contains(&name) {
            cx.fail(
                cx.ast.span(pattern),
                &format!(
                    "multiple assignments to name '{}' in pattern",
                    &cx.ast[name]
                ),
            );
            return false;
        }
        names.push(name);
    }
    true
}

/// Returns canonical capture order, following the first alternative of an OR.
pub(super) fn captures(ast: &Ast, id: PatternId) -> Vec<Name> {
    let mut names = Vec::new();
    capture_names(ast, id, &mut names);
    names
}

fn capture_names(ast: &Ast, id: PatternId, names: &mut Vec<Name>) {
    match ast[id] {
        Pattern::MatchAs { pattern, name } => {
            if let Some(pattern) = pattern {
                capture_names(ast, pattern, names);
            }
            names.extend(name);
        }
        Pattern::MatchStar { name } => names.extend(name),
        Pattern::MatchSequence { patterns } => {
            for &pattern in &ast[patterns] {
                capture_names(ast, pattern, names);
            }
        }
        Pattern::MatchMapping { patterns, rest, .. } => {
            for &pattern in &ast[patterns] {
                capture_names(ast, pattern, names);
            }
            names.extend(rest);
        }
        Pattern::MatchClass {
            patterns,
            kwd_patterns,
            ..
        } => {
            for &pattern in ast[patterns].iter().chain(&ast[kwd_patterns]) {
                capture_names(ast, pattern, names);
            }
        }
        Pattern::MatchOr { patterns } => capture_names(ast, ast[patterns][0], names),
        Pattern::MatchValue { .. } | Pattern::MatchSingleton { .. } => {}
    }
}
