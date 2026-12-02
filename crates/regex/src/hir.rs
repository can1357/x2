//! Regular expression Intermediate Representation (HIR + analysis).
//!
//! All three frontends (Rust regex parser, Python `_sre` bytecode translator, and JS `RegExp`
//! AST translator) lower into [`Hir`]. This keeps the optimizer, prefix analyzer, lazy-DFA
//! compiler, and AArch64/x86-64 JIT backends completely shared while preserving each language's
//! exact semantics (case-folding mode, line-terminator definition, word-boundary charset,
//! capture reset inside loops, and zero-width repeat guards).

use crate::charset::{CaseFold, CharSet};

/// Sentinel for an unset capture register.
pub const UNSET: usize = usize::MAX;

/// Which regex flavor's edge-case rules apply to this pattern.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Dialect {
    /// Rust / PCRE-like semantics (UTF-8 / bytes, `\n` line break, captures kept across loop iterations unless reset).
    Rust,
    /// Python `re` / `_sre` semantics (captures persist across loop iterations; `lastindex` tracked; `\n` line break; optional zero-width repeat guard armed after `min`).
    Python,
    /// ECMAScript `RegExp` semantics (loop iterations reset enclosed captures to `UNSET`; `\r\n\u2028\u2029` line terminators; optional zero-width repeat fails; lookarounds atomic; lookbehinds match right-to-left).
    JavaScript,
}

/// Zero-width assertion kinds.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Assertion {
    /// Start of input (`\A`, or non-multiline `^`).
    StartText,
    /// End of input (`\z` / `\Z` without trailing newline / JS non-multiline `$`).
    EndText,
    /// Python `\Z` / non-multiline `$`: end of input, OR right before a final `\n`.
    EndTextOrBeforeFinalNewline,
    /// Start of line (`(?m)^` in Rust/Python: `pos == 0 || prev == '\n'`).
    StartLineLf,
    /// End of line (`(?m)$` in Rust/Python: `pos == end || next == '\n'`).
    EndLineLf,
    /// Start of line in JS (`m` flag: `pos == 0 || is_js_line_terminator(prev)`).
    StartLineJs,
    /// End of line in JS (`m` flag: `pos == end || is_js_line_terminator(next)`).
    EndLineJs,
    /// Word boundary `\b` (ASCII `[0-9A-Za-z_]`).
    WordBoundaryAscii,
    /// Non-word boundary `\B` (ASCII).
    NotWordBoundaryAscii,
    /// Word boundary `\b` (Unicode `isalnum` + `_`).
    WordBoundaryUnicode,
    /// Non-word boundary `\B` (Unicode).
    NotWordBoundaryUnicode,
    /// Word boundary `\b` (JS `ui` extended: ASCII word + U+017F + U+212A).
    WordBoundaryJsExtended,
    /// Non-word boundary `\B` (JS `ui` extended).
    NotWordBoundaryJsExtended,
}

/// A single-character predicate.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Atom {
    /// Exact code point match.
    Char(u32),
    /// Case-folded code point match: `fold_char(ch, fold) == target` (where `target` is already folded).
    CharFold {
        /// Pre-folded target code point.
        target: u32,
        /// Folding rule to apply to subject characters.
        fold: CaseFold,
    },
    /// Any character except `\n`.
    AnyExceptLf,
    /// Any character except JS `LineTerminator` (`\n`, `\r`, U+2028, U+2029).
    AnyExceptJsLine,
    /// Any character at all (`(?s).`).
    Any,
    /// Membership in a normalized [`CharSet`], optionally negated.
    ///
    /// For case-insensitive classes, frontends pre-close the set under the relevant
    /// [`CaseFold`] rule (or set `fold != CaseFold::None` so the matcher folds first).
    Class {
        /// Sorted disjoint ranges of accepted (or excluded, if `negated`) code points.
        set: CharSet,
        /// Whether membership is inverted.
        negated: bool,
        /// Optional case fold applied to the subject character before testing `set`.
        fold: CaseFold,
    },
}

impl Atom {
    /// Evaluates this atom against a single subject code point `ch`.
    #[inline]
    pub fn matches(&self, ch: u32) -> bool {
        match self {
            Self::Char(c) => ch == *c,
            Self::CharFold { target, fold } => crate::charset::fold_char(ch, *fold) == *target,
            Self::AnyExceptLf => ch != 0x0A,
            Self::AnyExceptJsLine => !crate::charset::is_js_line_terminator(ch),
            Self::Any => true,
            Self::Class { set, negated, fold } => {
                let test = crate::charset::fold_char(ch, *fold);
                set.contains(test) != *negated
            }
        }
    }

    /// Converts this atom into an equivalent [`CharSet`] over `[0, domain_max]`.
    pub fn to_charset(&self, domain_max: u32) -> CharSet {
        match self {
            Self::Char(c) => {
                if *c <= domain_max {
                    CharSet::single(*c)
                } else {
                    CharSet::new()
                }
            }
            Self::CharFold { target, fold } => {
                let base = CharSet::single(*target);
                crate::charset::preimage(&base, *fold).clip(domain_max)
            }
            Self::AnyExceptLf => CharSet::single(0x0A).complement(domain_max),
            Self::AnyExceptJsLine => {
                let lt = CharSet::from_ranges(vec![(0x0A, 0x0A), (0x0D, 0x0D), (0x2028, 0x2029)]);
                lt.complement(domain_max)
            }
            Self::Any => CharSet::all(domain_max),
            Self::Class { set, negated, fold } => {
                let closed = if matches!(fold, CaseFold::None) {
                    set.clone()
                } else {
                    crate::charset::preimage(set, *fold)
                };
                if *negated {
                    closed.complement(domain_max)
                } else {
                    closed.clip(domain_max)
                }
            }
        }
    }

    /// Returns a 256-bit mask for code units `0..=255`.
    pub fn byte_mask(&self) -> [u64; 4] {
        let folds = match self {
            Self::CharFold { fold, .. } | Self::Class { fold, .. } => {
                crate::charset::latin1_folds(*fold)
            }
            _ => crate::charset::latin1_folds(CaseFold::None),
        };
        let mut mask = [0u64; 4];
        for (b, &folded) in (0u32..).zip(folds) {
            let hit = match self {
                Self::CharFold { target, .. } => folded == *target,
                Self::Class { set, negated, .. } => set.contains(folded) != *negated,
                _ => self.matches(b),
            };
            if hit {
                mask[(b >> 6) as usize] |= 1u64 << (b & 63);
            }
        }
        mask
    }

    /// If this atom matches only a single byte/char in `[0, domain_max]`, returns it.
    pub fn single_char(&self, domain_max: u32) -> Option<u32> {
        match self {
            Self::Char(c) if *c <= domain_max => Some(*c),
            Self::Class {
                set,
                negated: false,
                fold: CaseFold::None,
            } => set.single_char().filter(|&c| c <= domain_max),
            _ => None,
        }
    }
}

/// High-level regex expression tree shared by all frontends and backends.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Expr {
    /// Matches the empty string.
    Empty,
    /// Always fails (e.g. an empty class `[]` or SRE `FAILURE`).
    Fail,
    /// Single character atom.
    Atom(Atom),
    /// Exact sequence of literal code points (fused from adjacent exact `Atom::Char` nodes).
    Literal(Vec<u32>),
    /// Concatenation of expressions.
    Concat(Vec<Self>),
    /// Ordered alternation (leftmost-first priority).
    Alt(Vec<Self>),
    /// Zero-width assertion.
    Assert(Assertion),
    /// Capturing group (1-based `index`, where group 0 is the full match).
    Capture {
        /// 1-based group index.
        index: usize,
        /// Enclosed sub-expression.
        body: Box<Self>,
    },
    /// Quantified repetition of a single [`Atom`] (no captures, never zero-width).
    RepeatAtom {
        /// Repeated character atom.
        atom: Atom,
        /// Minimum number of repetitions.
        min: u32,
        /// Maximum number of repetitions (`u32::MAX` means unbounded).
        max: u32,
        /// Greedy (`true`) vs lazy (`false`).
        greedy: bool,
        /// Possessive (`a++`, `a*+`, etc.): never backtracks once matched.
        possessive: bool,
    },
    /// Quantified repetition of a general sub-expression.
    Repeat {
        /// Repeated body.
        body: Box<Self>,
        /// Minimum number of repetitions.
        min: u32,
        /// Maximum number of repetitions (`u32::MAX` means unbounded).
        max: u32,
        /// Greedy (`true`) vs lazy (`false`).
        greedy: bool,
        /// Possessive (atomic commit after each/all iterations).
        possessive: bool,
        /// 1-based capture group range `[clear_first, clear_end)` to reset on each iteration
        /// (non-empty for JS dialect; empty for Python/Rust).
        clear_first: usize,
        /// Exclusive upper bound of capture groups to reset on each iteration.
        clear_end: usize,
    },
    /// Atomic group `(?>...)`: commits on first body match and discards inner choice points.
    Atomic(Box<Self>),
    /// Lookahead `(?=...)` / `(?!...)` or lookbehind `(?<=...)` / `(?<!...)`.
    Look {
        /// Lookaround body.
        body: Box<Self>,
        /// `true` for lookbehind, `false` for lookahead.
        behind: bool,
        /// `true` for negative (`(?!...)` / `(?<!...)`), `false` for positive.
        negative: bool,
        /// For Python fixed-width lookbehind, the exact step-back width in code units;
        /// `None` for JS variable-width right-to-left lookbehind.
        fixed_back: Option<usize>,
    },
    /// Backreference to one or more capture groups (JS duplicate named groups list all indices).
    BackRef {
        /// 1-based group indices (tried in order; first participating group is matched).
        groups: Vec<usize>,
        /// Case-folding rule for comparison.
        fold: CaseFold,
    },
    /// Python conditional `(?(id/name)yes-pattern|no-pattern)`.
    GroupExists {
        /// 1-based capture group index to test.
        group: usize,
        /// Branch taken when `group` participated.
        yes: Box<Self>,
        /// Branch taken when `group` did not participate.
        no: Box<Self>,
    },
}

/// Complete compiled HIR plus metadata produced by any frontend.
#[derive(Clone, Debug)]
pub struct Hir {
    /// Root expression.
    pub root: Expr,
    /// Number of capturing groups (excluding group 0).
    pub captures: usize,
    /// Named capture groups in declaration order: `(name, 1-based group indices)`.
    pub names: Vec<(String, Vec<usize>)>,
    /// Dialect semantics.
    pub dialect: Dialect,
    /// Whether the match must track Python's `lastindex` (most recently closed group).
    pub track_lastindex: bool,
}

impl Hir {
    /// Normalizes the expression tree in place: flattens nested `Concat`/`Alt`,
    /// fuses adjacent `Atom::Char` into `Literal`, lifts single-atom `Repeat` into
    /// `RepeatAtom`, and simplifies trivial repeats (`{0,0}`, `{1,1}`).
    pub fn optimize(&mut self) {
        let root = core::mem::replace(&mut self.root, Expr::Empty);
        self.root = optimize_expr(root);
        settle_lazy(&mut self.root);
    }
}

/// Largest code point any frontend's atoms test.
const MAX_CODE_POINT: u32 = 0x10_FFFF;

/// Makes greedy every lazy single-atom repeat (also inside a capture) that the next item of
/// its concatenation can only follow at the end of the repeat's run: where the subject ends
/// or holds a character the atom rejects ([`starts_outside`]). Then the lazy repeat's first
/// successful stop and the greedy one's last are the same single position, so the match and
/// its captures are unchanged, while a greedy run scans in one loop instead of trying the
/// continuation after every character (`(.*?)(?:\n|$)` costs one scan, not one attempt per
/// character).
fn settle_lazy(expr: &mut Expr) {
    match expr {
        Expr::Concat(items) => {
            items.iter_mut().for_each(settle_lazy);
            for i in 1..items.len() {
                let (head, rest) = items.split_at_mut(i);
                if let Some(Expr::RepeatAtom { atom, greedy, possessive: false, .. }) = lazy_run(&mut head[i - 1])
                    && !*greedy
                    && starts_outside(&rest[0], &atom.to_charset(MAX_CODE_POINT))
                {
                    *greedy = true;
                }
            }
        }
        Expr::Alt(items) => items.iter_mut().for_each(settle_lazy),
        // A JavaScript lookbehind matches right to left: what follows a repeat there is the
        // item before it. Lookbehinds keep their quantifiers as written.
        Expr::Capture { body, .. }
        | Expr::Repeat { body, .. }
        | Expr::Atomic(body)
        | Expr::Look { body, behind: false, .. } => settle_lazy(body),
        Expr::GroupExists { yes, no, .. } => {
            settle_lazy(yes);
            settle_lazy(no);
        }
        _ => {}
    }
}

/// The single-atom repeat `expr` is, directly or as the whole body of (nested) captures.
fn lazy_run(expr: &mut Expr) -> Option<&mut Expr> {
    match expr {
        Expr::RepeatAtom { .. } => Some(expr),
        Expr::Capture { body, .. } => lazy_run(body),
        _ => None,
    }
}

/// Whether every match of `expr` begins at a position that is the end of the subject or holds
/// a character outside `run`: never inside a run of `run`'s characters. Conservative.
fn starts_outside(expr: &Expr, run: &CharSet) -> bool {
    let outside = |atom: &Atom| atom.to_charset(MAX_CODE_POINT).intersect(run).is_empty();
    let lacks = |points: &[u32]| points.iter().all(|&point| !run.contains(point));
    match expr {
        Expr::Atom(atom) => outside(atom),
        Expr::Literal(points) => points.first().is_some_and(|&first| !run.contains(first)),
        Expr::Concat(items) => items.first().is_some_and(|first| starts_outside(first, run)),
        Expr::Alt(items) => items.iter().all(|item| starts_outside(item, run)),
        Expr::Capture { body, .. } | Expr::Atomic(body) => starts_outside(body, run),
        Expr::Look { body, behind: false, negative: false, .. } => starts_outside(body, run),
        Expr::RepeatAtom { atom, min, .. } => *min > 0 && outside(atom),
        Expr::Repeat { body, min, .. } => *min > 0 && starts_outside(body, run),
        Expr::Assert(Assertion::EndText) => true,
        Expr::Assert(Assertion::EndTextOrBeforeFinalNewline | Assertion::EndLineLf) => lacks(&[0x0A]),
        Expr::Assert(Assertion::EndLineJs) => lacks(&[0x0A, 0x0D, 0x2028, 0x2029]),
        _ => false,
    }
}

fn optimize_expr(expr: Expr) -> Expr {
    match expr {
        Expr::Empty | Expr::Fail | Expr::Atom(_) | Expr::Assert(_) | Expr::BackRef { .. } => expr,
        Expr::Literal(v) => match v.len() {
            0 => Expr::Empty,
            1 => Expr::Atom(Atom::Char(v[0])),
            _ => Expr::Literal(v),
        },
        Expr::Concat(items) => {
            let mut flat = Vec::with_capacity(items.len());
            for item in items {
                match optimize_expr(item) {
                    Expr::Empty => {}
                    Expr::Fail => return Expr::Fail,
                    Expr::Concat(sub) => flat.extend(sub),
                    other => flat.push(other),
                }
            }
            // Fuse adjacent exact characters / literals.
            let mut fused: Vec<Expr> = Vec::with_capacity(flat.len());
            for item in flat {
                match (fused.last_mut(), item) {
                    (Some(Expr::Literal(buf)), Expr::Atom(Atom::Char(c))) => buf.push(c),
                    (Some(Expr::Literal(buf)), Expr::Literal(more)) => buf.extend(more),
                    (Some(Expr::Atom(Atom::Char(a))), Expr::Atom(Atom::Char(b))) => {
                        let a = *a;
                        *fused.last_mut().expect("last exists") = Expr::Literal(vec![a, b]);
                    }
                    (Some(Expr::Atom(Atom::Char(a))), Expr::Literal(mut more)) => {
                        let a = *a;
                        more.insert(0, a);
                        *fused.last_mut().expect("last exists") = Expr::Literal(more);
                    }
                    (_, other) => fused.push(other),
                }
            }
            match fused.len() {
                0 => Expr::Empty,
                1 => fused.pop().expect("len 1"),
                _ => Expr::Concat(fused),
            }
        }
        Expr::Alt(branches) => {
            let mut flat = Vec::with_capacity(branches.len());
            for branch in branches {
                match optimize_expr(branch) {
                    Expr::Fail => {}
                    Expr::Alt(sub) => flat.extend(sub),
                    other => flat.push(other),
                }
            }
            match flat.len() {
                0 => Expr::Fail,
                1 => flat.pop().expect("len 1"),
                _ => Expr::Alt(flat),
            }
        }
        Expr::Capture { index, body } => Expr::Capture {
            index,
            body: Box::new(optimize_expr(*body)),
        },
        Expr::RepeatAtom {
            atom,
            min,
            max,
            greedy,
            possessive,
        } => {
            if max == 0 {
                Expr::Empty
            } else if min == 1 && max == 1 {
                Expr::Atom(atom)
            } else {
                Expr::RepeatAtom {
                    atom,
                    min,
                    max,
                    greedy,
                    possessive,
                }
            }
        }
        Expr::Repeat {
            body,
            min,
            max,
            greedy,
            possessive,
            clear_first,
            clear_end,
        } => {
            let body = optimize_expr(*body);
            if max == 0 {
                return Expr::Empty;
            }
            if min == 1 && max == 1 && clear_first == clear_end {
                return body;
            }
            if clear_first == clear_end
                && let Expr::Atom(atom) = body
            {
                return Expr::RepeatAtom {
                    atom,
                    min,
                    max,
                    greedy,
                    possessive,
                };
            }
            Expr::Repeat {
                body: Box::new(body),
                min,
                max,
                greedy,
                possessive,
                clear_first,
                clear_end,
            }
        }
        Expr::Atomic(body) => {
            let body = optimize_expr(*body);
            match body {
                Expr::Empty | Expr::Fail | Expr::Atom(_) | Expr::Literal(_) | Expr::Assert(_) => {
                    body
                }
                other => Expr::Atomic(Box::new(other)),
            }
        }
        Expr::Look {
            body,
            behind,
            negative,
            fixed_back,
        } => Expr::Look {
            body: Box::new(optimize_expr(*body)),
            behind,
            negative,
            fixed_back,
        },
        Expr::GroupExists { group, yes, no } => Expr::GroupExists {
            group,
            yes: Box::new(optimize_expr(*yes)),
            no: Box::new(optimize_expr(*no)),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::Atom;
    use crate::charset::{CaseFold, CharSet};

    /// The byte mask of a folded atom, read from the per-fold Latin-1 table, is the atom's
    /// own per-character test.
    #[test]
    fn folded_byte_masks_match_the_atoms() {
        let folds = [
            CaseFold::None,
            CaseFold::Ascii,
            CaseFold::PythonUnicode,
            CaseFold::JsLegacy,
            CaseFold::JsUnicode,
        ];
        for fold in folds {
            // 'k' (with KELVIN SIGN), 'µ' (with GREEK MU), 'ÿ' (upper-cases outside Latin-1).
            let mut atoms: Vec<Atom> = [
                u32::from(b'k'),
                u32::from(b'K'),
                0xB5,
                0x39C,
                0x3BC,
                0xFF,
                0x178,
            ]
            .into_iter()
            .map(|cp| Atom::CharFold {
                target: crate::charset::fold_char(cp, fold),
                fold,
            })
            .collect();
            for negated in [false, true] {
                atoms.push(Atom::Class {
                    set: CharSet::from_ranges(vec![
                        (u32::from(b'a'), u32::from(b'f')),
                        (0xE0, 0xFE),
                    ]),
                    negated,
                    fold,
                });
            }
            for atom in &atoms {
                let mask = atom.byte_mask();
                for b in 0u32..=255 {
                    let bit = mask[(b >> 6) as usize] >> (b & 63) & 1 == 1;
                    assert_eq!(bit, atom.matches(b), "{atom:?} at {b:#x}");
                }
            }
        }
    }
}
