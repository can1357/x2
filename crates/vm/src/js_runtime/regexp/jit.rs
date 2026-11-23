//! Translation from ECMAScript `RegExp` AST ([`super::syntax::Pattern`]) into
//! `regex::hir::Hir` for shared-engine execution and incremental search.

use regex::charset::{CaseFold, CharSet as JitCharSet};
use regex::hir::{Assertion, Atom, Dialect, Expr, Hir};
use regex::CompiledRegex;

use super::charset;
use super::syntax::{Mode, Node, Pattern};

/// Translates a parsed ECMAScript `RegExp` pattern into a [`CompiledRegex`].
pub(super) fn compile_js(
    pattern: &Pattern,
    mode: Mode,
    unicode: bool,
    sets: bool,
) -> Option<CompiledRegex> {
    let root = translate_node(&pattern.node, mode, unicode, sets)?;
    let hir = Hir {
        root,
        captures: pattern.captures,
        // JS publishes names from its own Program; the matcher uses numeric capture indices.
        names: Vec::new(),
        dialect: Dialect::JavaScript,
        track_lastindex: false,
    };
    Some(CompiledRegex::from_hir(hir))
}

fn translate_node(node: &Node, mode: Mode, unicode: bool, sets: bool) -> Option<Expr> {
    Some(match node {
        Node::Empty => Expr::Empty,
        Node::Char(c) => {
            if mode.ignore_case {
                let fold = if unicode {
                    CaseFold::JsUnicode
                } else {
                    CaseFold::JsLegacy
                };
                Expr::Atom(Atom::CharFold {
                    target: charset::canonicalize(*c, unicode),
                    fold,
                })
            } else {
                Expr::Atom(Atom::Char(*c))
            }
        }
        Node::Any => Expr::Atom(if mode.dot_all {
            Atom::Any
        } else {
            Atom::AnyExceptJsLine
        }),
        Node::Class { set, invert } => {
            let cs = JitCharSet::from_sorted_ranges(set.ranges());
            let fold = match (mode.ignore_case, sets) {
                (false, _) => CaseFold::None,
                (true, true) => CaseFold::JsUnicode,
                (true, false) => {
                    if unicode {
                        CaseFold::JsUnicode
                    } else {
                        CaseFold::JsLegacy
                    }
                }
            };
            // Outside `v`, close the set under Canonicalize before applying negation.
            // In `v` the parser has already canonicalized the set.
            if mode.ignore_case && !sets {
                let closed = regex::charset::close_case_fold(&cs, fold);
                Expr::Atom(Atom::Class {
                    set: closed,
                    negated: *invert,
                    fold: CaseFold::None,
                })
            } else {
                Expr::Atom(Atom::Class {
                    set: cs,
                    negated: *invert,
                    fold,
                })
            }
        }
        Node::Seq(nodes) => {
            let mut items = Vec::with_capacity(nodes.len());
            for n in nodes {
                items.push(translate_node(n, mode, unicode, sets)?);
            }
            Expr::Concat(items)
        }
        Node::Alt(alts) => {
            let mut branches = Vec::with_capacity(alts.len());
            for a in alts {
                branches.push(translate_node(a, mode, unicode, sets)?);
            }
            Expr::Alt(branches)
        }
        Node::Capture { node, index } => Expr::Capture {
            index: *index,
            body: Box::new(translate_node(node, mode, unicode, sets)?),
        },
        Node::Repeat {
            node,
            min,
            max,
            greedy,
            first,
            end,
        } => {
            let body = translate_node(node, mode, unicode, sets)?;
            if first == end
                && let Expr::Atom(atom) = body
            {
                Expr::RepeatAtom {
                    atom,
                    min: *min,
                    max: *max,
                    greedy: *greedy,
                    possessive: false,
                }
            } else {
                Expr::Repeat {
                    body: Box::new(body),
                    min: *min,
                    max: *max,
                    greedy: *greedy,
                    possessive: false,
                    clear_first: *first,
                    clear_end: *end,
                }
            }
        }
        Node::LineStart => Expr::Assert(if mode.multiline {
            Assertion::StartLineJs
        } else {
            Assertion::StartText
        }),
        Node::LineEnd => Expr::Assert(if mode.multiline {
            Assertion::EndLineJs
        } else {
            Assertion::EndText
        }),
        Node::WordBoundary { negated } => {
            let extended = unicode && mode.ignore_case;
            Expr::Assert(match (*negated, extended) {
                (false, false) => Assertion::WordBoundaryAscii,
                (true, false) => Assertion::NotWordBoundaryAscii,
                (false, true) => Assertion::WordBoundaryJsExtended,
                (true, true) => Assertion::NotWordBoundaryJsExtended,
            })
        }
        Node::Look {
            node,
            behind,
            negative,
        } => {
            let body = translate_node(node, mode, unicode, sets)?;
            // Native code matches lookbehind forwards from a fixed offset. Keep the
            // original right-to-left matcher when the two are not equivalent.
            let fixed_back = if *behind {
                Some(fixed_simple_width(&body)?)
            } else {
                Some(0)
            };
            Expr::Look {
                body: Box::new(body),
                behind: *behind,
                negative: *negative,
                fixed_back,
            }
        }
        Node::BackRef(_) if mode.ignore_case => return None, // No native case-folded JS backreferences.
        Node::BackRef(groups) => Expr::BackRef { groups: groups.clone(), fold: CaseFold::None },
        Node::Modified { node, mode } => translate_node(node, *mode, unicode, sets)?,
    })
}

/// Returns `Some(width)` if a JS lookbehind body is purely fixed-width without captures,
/// backreferences, or nested lookarounds (so forward matching from `pos - width` is identical
/// to right-to-left matching).
fn fixed_simple_width(expr: &Expr) -> Option<usize> {
    match expr {
        Expr::Empty | Expr::Assert(_) => Some(0),
        Expr::Atom(_) => Some(1),
        Expr::Literal(v) => Some(v.len()),
        Expr::Concat(items) => {
            let mut total = 0usize;
            for item in items {
                total = total.checked_add(fixed_simple_width(item)?)?;
            }
            Some(total)
        }
        Expr::Alt(branches) => {
            let first = fixed_simple_width(branches.first()?)?;
            for b in &branches[1..] {
                if fixed_simple_width(b)? != first {
                    return None;
                }
            }
            Some(first)
        }
        Expr::RepeatAtom { min, max, .. } if min == max => Some(*min as usize),
        _ => None,
    }
}
