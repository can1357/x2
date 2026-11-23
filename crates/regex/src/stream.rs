//! Exact incremental existence checks for the regular subset of the shared HIR.

use std::collections::HashMap;
use std::mem::size_of_val;

use crate::charset::{is_ascii_word, is_js_line_terminator, is_js_word, is_unicode_word};
use crate::dfa::{NfaAlphabet, NfaNode, lower};
use crate::hir::{Assertion, Atom, Hir};

const EDGE: u8 = 1; // Beginning in `before`, end in `after`.
const LF: u8 = 2;
const JS_LINE: u8 = 4;
const ASCII_WORD: u8 = 8;
const UNICODE_WORD: u8 = 16;
const JS_WORD: u8 = 32;
const FINAL_LF: u8 = 64;

const fn holds(kind: Assertion, before: u8, after: u8) -> bool {
    use Assertion::*;
    match kind {
        StartText => before & EDGE != 0,
        EndText => after & EDGE != 0,
        EndTextOrBeforeFinalNewline => after & (EDGE | FINAL_LF) != 0,
        StartLineLf => before & (EDGE | LF) != 0,
        EndLineLf => after & (EDGE | LF) != 0,
        StartLineJs => before & (EDGE | JS_LINE) != 0,
        EndLineJs => after & (EDGE | JS_LINE) != 0,
        WordBoundaryAscii => (before ^ after) & ASCII_WORD != 0,
        NotWordBoundaryAscii => (before ^ after) & ASCII_WORD == 0,
        WordBoundaryUnicode => (before ^ after) & UNICODE_WORD != 0,
        NotWordBoundaryUnicode => (before ^ after) & UNICODE_WORD == 0,
        WordBoundaryJsExtended => (before ^ after) & JS_WORD != 0,
        NotWordBoundaryJsExtended => (before ^ after) & JS_WORD == 0,
    }
}

#[derive(Clone, Copy, Debug)]
enum Predicate {
    Literal(u32),
    Atom(u32),
}

#[derive(Default)]
struct Alphabet {
    atoms: Vec<Atom>,
    // Unrolled repetitions can refer to the same class many times. Copy it only once.
    ids: HashMap<*const Atom, u32>,
    uses: u8,
}

impl NfaAlphabet for Alphabet {
    type Test = Predicate;
    type Guard = Assertion;

    fn literal(&mut self, ch: u32) -> Predicate {
        Predicate::Literal(ch)
    }

    fn atom(&mut self, atom: &Atom) -> Predicate {
        if let Atom::Char(ch) = atom {
            return self.literal(*ch);
        }
        let id = self.ids.entry(std::ptr::from_ref(atom)).or_insert_with(|| {
            let id = self.atoms.len() as u32;
            self.atoms.push(atom.clone());
            id
        });
        Predicate::Atom(*id)
    }

    fn assertion(&mut self, assertion: Assertion) -> Option<Assertion> {
        use Assertion::*;
        self.uses |= match assertion {
            StartText | EndText => 0,
            StartLineLf | EndLineLf => LF,
            EndTextOrBeforeFinalNewline => FINAL_LF,
            StartLineJs | EndLineJs => JS_LINE,
            WordBoundaryAscii | NotWordBoundaryAscii => ASCII_WORD,
            WordBoundaryUnicode | NotWordBoundaryUnicode => UNICODE_WORD,
            WordBoundaryJsExtended | NotWordBoundaryJsExtended => JS_WORD,
        };
        Some(assertion)
    }
}

#[derive(Debug)]
struct Program {
    nodes: Vec<NfaNode<Predicate, Assertion>>,
    atoms: Vec<Atom>,
    restart: Option<u32>,
    uses: u8,
}

#[derive(Clone, Copy)]
struct Symbol {
    ch: u32,
    flags: u8,
}

impl Program {
    fn symbol(&self, ch: u32) -> Symbol {
        let mut flags = 0;
        if self.uses & LF != 0 && ch == 10 {
            flags |= LF;
        }
        if self.uses & JS_LINE != 0 && is_js_line_terminator(ch) {
            flags |= JS_LINE;
        }
        if self.uses & ASCII_WORD != 0 && is_ascii_word(ch) {
            flags |= ASCII_WORD;
        }
        if self.uses & UNICODE_WORD != 0 && is_unicode_word(ch) {
            flags |= UNICODE_WORD;
        }
        if self.uses & JS_WORD != 0 && is_js_word(ch, true) {
            flags |= JS_WORD;
        }
        Symbol { ch, flags }
    }
}

const EOF: Symbol = Symbol { ch: 0, flags: EDGE };

#[derive(Debug)]
struct Closure {
    stack: Vec<u32>,
    seen: Vec<u32>,
    generation: u32,
}

impl Closure {
    fn add(&mut self, node: u32) {
        let mark = &mut self.seen[node as usize];
        if *mark != self.generation {
            *mark = self.generation;
            self.stack.push(node);
        }
    }

    fn run(
        &mut self,
        program: &Program,
        core: &[u32],
        before: u8,
        symbol: Symbol,
        mut successor: impl FnMut(u32),
    ) -> bool {
        self.generation = self.generation.wrapping_add(1);
        if self.generation == 0 {
            self.seen.fill(0);
            self.generation = 1;
        }
        self.stack.clear();
        for &id in core {
            self.add(id);
        }
        if let Some(id) = program.restart {
            self.add(id);
        }
        while let Some(id) = self.stack.pop() {
            match program.nodes[id as usize] {
                NfaNode::Match => return true,
                NfaNode::Split { out1, out2 } => {
                    self.add(out1);
                    self.add(out2);
                }
                NfaNode::Assert { kind, out } if holds(kind, before, symbol.flags) => self.add(out),
                NfaNode::Consume { test, out } if symbol.flags & EDGE == 0 => {
                    let passes = match test {
                        Predicate::Literal(ch) => symbol.ch == ch,
                        Predicate::Atom(id) => program.atoms[id as usize].matches(symbol.ch),
                    };
                    if passes {
                        successor(out);
                    }
                }
                _ => {}
            }
        }
        false
    }
}

/// Incremental search over appended chunks. Owns its automaton and retains no chunks.
/// A match depending on the current end of input may disappear on the next push.
#[derive(Debug)]
pub struct RegexStream {
    program: Program,
    closure: Closure,
    core: Vec<u32>,
    next: Vec<u32>,
    before: u8,
    // The only ambiguous trailing symbols: Python's potentially final LF or an unpaired
    // UTF-16 high surrogate. The committed frontier stops immediately before this symbol.
    pending: Option<u16>,
    settled: bool,
    matched: bool,
}

impl RegexStream {
    pub(crate) fn new(hir: &Hir, anchored: bool) -> Option<Self> {
        let mut alphabet = Alphabet::default();
        let (nodes, start) = lower(hir, &mut alphabet)?;
        let n = nodes.len();
        let mut core = Vec::with_capacity(n);
        if anchored {
            core.push(start);
        }
        let mut stream = Self {
            program: Program {
                nodes,
                atoms: alphabet.atoms,
                uses: alphabet.uses,
                restart: (!anchored).then_some(start),
            },
            closure: Closure {
                stack: Vec::with_capacity(n),
                seen: vec![0; n],
                generation: 0,
            },
            core,
            next: Vec::with_capacity(n),
            before: EDGE,
            pending: None,
            settled: false,
            matched: false,
        };
        stream.refresh();
        Some(stream)
    }

    /// Heap storage owned by this stream, excluding the inline `RegexStream` itself.
    /// All scratch space is reserved at construction; pushes do not change this size.
    pub fn external_bytes(&self) -> usize {
        let classes: usize = self
            .program
            .atoms
            .iter()
            .map(|atom| match atom {
                Atom::Class { set, .. } => size_of_val(set.ranges()),
                _ => 0,
            })
            .sum();
        classes
            + self.program.atoms.capacity() * size_of::<Atom>()
            + self.program.nodes.capacity() * size_of::<NfaNode<Predicate, Assertion>>()
            + (self.core.capacity()
                + self.next.capacity()
                + self.closure.stack.capacity()
                + self.closure.seen.capacity())
                * size_of::<u32>()
    }

    /// Whether a match exists in the input seen so far, including at its current end.
    pub const fn matched(&self) -> bool {
        self.matched
    }

    /// Append Unicode scalar values from a UTF-8 string.
    pub fn push_str(&mut self, chunk: &str) {
        self.push_points(chunk.chars().map(u32::from));
    }

    /// Append one independent code point per byte (Latin-1, not UTF-8).
    pub fn push_bytes(&mut self, bytes: &[u8]) {
        self.push_points(bytes.iter().copied().map(u32::from));
    }

    /// Append independent code points, including lone surrogates. Unlike [`Self::push_utf16`],
    /// this does not pair adjacent surrogate values.
    pub fn push_points(&mut self, points: impl IntoIterator<Item = u32>) {
        if self.settled {
            return;
        }
        let mut points = points.into_iter();
        let Some(first) = points.next() else { return };
        for ch in std::iter::once(first).chain(points) {
            self.flush_pending();
            if self.settled {
                break;
            }
            self.point(ch);
            if self.settled {
                break;
            }
        }
        self.refresh();
    }

    /// Append UTF-16, combining surrogate pairs even across calls. A trailing high surrogate
    /// counts as a lone code point until a subsequent UTF-16 chunk supplies a low surrogate.
    pub fn push_utf16(&mut self, units: &[u16]) {
        if self.settled || units.is_empty() {
            return;
        }
        for &unit in units {
            if let (Some(high @ 0xd800..=0xdbff), low @ 0xdc00..=0xdfff) = (self.pending, unit) {
                self.pending = None;
                self.commit(0x10000 + (u32::from(high - 0xd800) << 10) + u32::from(low - 0xdc00));
            } else {
                self.flush_pending();
                if self.settled {
                    break;
                }
                if (0xd800..=0xdbff).contains(&unit) {
                    self.pending = Some(unit);
                } else {
                    self.point(u32::from(unit));
                }
            }
            if self.settled {
                break;
            }
        }
        self.refresh();
    }

    fn point(&mut self, ch: u32) {
        if ch == 10 && self.program.uses & FINAL_LF != 0 {
            self.pending = Some(10);
        } else {
            self.commit(ch);
        }
    }

    fn flush_pending(&mut self) {
        if let Some(unit) = self.pending.take() {
            self.commit(u32::from(unit));
        }
    }

    fn step(&mut self, symbol: Symbol) -> bool {
        self.next.clear();
        self.closure
            .run(&self.program, &self.core, self.before, symbol, |out| {
                self.next.push(out);
            })
    }

    fn commit(&mut self, ch: u32) {
        let symbol = self.program.symbol(ch);
        self.settled = self.step(symbol);
        std::mem::swap(&mut self.core, &mut self.next);
        self.before = symbol.flags;
    }

    fn refresh(&mut self) {
        self.matched = if self.settled {
            true
        } else if let Some(unit) = self.pending {
            let mut symbol = self.program.symbol(u32::from(unit));
            if unit == 10 {
                symbol.flags |= FINAL_LF;
            }
            self.step(symbol)
                || self
                    .closure
                    .run(&self.program, &self.next, symbol.flags, EOF, |_| {})
        } else {
            self.closure
                .run(&self.program, &self.core, self.before, EOF, |_| {})
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CompiledRegex;
    use crate::hir::{Dialect, Expr};
    use crate::input::Input;
    use crate::interp::MatchOptions;
    use crate::parser::{ParseFlags, parse};

    fn parse_hir(pattern: &str) -> Hir {
        parse(pattern, ParseFlags::new()).unwrap()
    }

    fn from_root(root: Expr, anchored: bool) -> RegexStream {
        let hir = Hir {
            root,
            dialect: Dialect::Python,
            captures: 0,
            names: vec![],
            track_lastindex: false,
        };
        RegexStream::new(&hir, anchored).unwrap()
    }

    #[test]
    fn each_chunk_boundary_matches_the_interpreter() {
        for (pattern, text) in [
            ("", "é!"),
            (r"(?i)\b[éß]{1,3}x?\b", "0 ééx2 ß!"),
            (r"(?m)^β+$", "x\nββa\nβ\n!"),
            (r"\A(a?)*b\z", "aaaba"),
            (r"((aa?)*)+b", "aaaaaaaaaa!"),
        ] {
            let engine = CompiledRegex::from_hir(parse_hir(pattern));
            for anchored in [false, true] {
                let opts = MatchOptions {
                    anchored,
                    ..MatchOptions::default()
                };
                let prefixes: Vec<_> = (0..=text.len())
                    .filter(|&at| text.is_char_boundary(at))
                    .map(|at| {
                        (
                            at,
                            engine
                                .exec_interp(Input::Utf8(&text[..at]), 0, at, opts)
                                .is_some(),
                        )
                    })
                    .collect();
                for (i, &(split, first)) in prefixes.iter().enumerate() {
                    for &(end, second) in &prefixes[i..] {
                        let mut stream = RegexStream::new(engine.hir(), anchored).unwrap();
                        assert_eq!(stream.matched(), prefixes[0].1, "{pattern}");
                        stream.push_str(&text[..split]);
                        assert_eq!(stream.matched(), first, "{pattern}: {split}");
                        stream.push_str(&text[split..end]);
                        assert_eq!(stream.matched(), second, "{pattern}: {split}..{end}");
                    }
                }
            }
        }
    }

    #[test]
    fn python_final_newline_is_tentative_even_when_consumed() {
        for suffix in [Expr::Empty, Expr::Literal(vec![10])] {
            let consumes_lf = suffix != Expr::Empty;
            let mut stream = from_root(
                Expr::Concat(vec![
                    Expr::Literal(vec![102, 111, 111]),
                    Expr::Assert(Assertion::EndTextOrBeforeFinalNewline),
                    suffix,
                ]),
                false,
            );
            stream.push_bytes(b"xfoo");
            assert_eq!(stream.matched(), !consumes_lf);
            stream.push_bytes(b"\n");
            assert!(stream.matched());
            stream.push_str("");
            assert!(stream.matched());
            stream.push_bytes(b"\n");
            assert!(!stream.matched());
            stream.push_bytes(b"foo\n");
            assert!(stream.matched());
            stream.push_bytes(b"x");
            assert!(!stream.matched());
        }
    }

    #[test]
    fn utf16_pending_and_independent_code_points() {
        let (high, low) = (0xd83d, 0xde00);
        let tests = [
            (u32::from(high), true, false),
            (u32::from(low), false, false),
            (0x1f600, false, true),
        ];
        for (ch, before_pair, after_pair) in tests {
            let mut stream = from_root(Expr::Atom(Atom::Char(ch)), false);
            stream.push_utf16(&[high]);
            stream.push_points([]);
            stream.push_utf16(&[]);
            assert_eq!(stream.matched(), before_pair);
            stream.push_utf16(&[low]);
            assert_eq!(stream.matched(), after_pair);

            let mut units = from_root(Expr::Atom(Atom::Char(ch)), false);
            units.push_points([high, low].map(u32::from));
            assert_eq!(units.matched(), ch != 0x1f600);
        }
        let mut mixed = from_root(Expr::Literal(vec![u32::from(high), u32::from(low)]), true);
        mixed.push_utf16(&[high]);
        mixed.push_points([u32::from(low)]);
        assert!(mixed.matched());
        let mut twice = from_root(Expr::Literal(vec![u32::from(high), 0x1f600]), true);
        twice.push_utf16(&[high, high]);
        twice.push_utf16(&[low]);
        assert!(twice.matched());
    }

    #[test]
    fn dialect_specific_position_flags() {
        let word = |kind, ch: char| {
            let mut stream = from_root(
                Expr::Concat(vec![Expr::Literal(vec![u32::from(ch)]), Expr::Assert(kind)]),
                true,
            );
            stream.push_points([u32::from(ch)]);
            stream.matched()
        };
        assert!(word(Assertion::WordBoundaryJsExtended, '\u{212a}'));
        assert!(word(Assertion::NotWordBoundaryAscii, '\u{212a}'));
        assert!(word(Assertion::WordBoundaryUnicode, 'β'));
        assert!(word(Assertion::NotWordBoundaryJsExtended, 'β'));

        let mut lines = from_root(
            Expr::Concat(vec![
                Expr::Assert(Assertion::StartLineJs),
                Expr::Atom(Atom::Char(97)),
                Expr::Assert(Assertion::EndLineJs),
            ]),
            false,
        );
        lines.push_str("x\u{2028}a");
        assert!(lines.matched());
        lines.push_str("b");
        assert!(!lines.matched());
        lines.push_str("\ra\u{2029}b");
        assert!(lines.matched());
    }

    #[test]
    fn rejects_nonregular_and_over_budget_patterns() {
        for pattern in [
            r"(x)\1",
            "(?=x)x",
            "(?>x|xy)y",
            "a*+a",
            "a{129}",
            "(a{100}b){100}",
        ] {
            assert!(
                RegexStream::new(&parse_hir(pattern), false).is_none(),
                "{pattern}"
            );
        }
        let hir = parse_hir(&"x".repeat(2046));
        assert!(RegexStream::new(&hir, false).is_some());
        assert!(crate::dfa::LazyDfa::compile(&hir, false).is_none());
    }

    #[test]
    #[cfg(not(target_family = "wasm"))]
    fn dfa_snapshot_never_invalidates_a_row_during_prefill() {
        let dfa = crate::dfa::LazyDfa::compile(&parse_hir("a[ab]{9}c"), false).unwrap();
        let snapshot = dfa.build_snapshot(usize::MAX);
        assert_eq!(snapshot.rows.len(), snapshot.num_states);
        assert_eq!(dfa.first_match_end(b"aaaaaaaaaac", 0, 11), Some(11));
        assert_eq!(dfa.first_match_end(b"", 1, 0), None);
        assert_eq!(dfa.first_match_end(b"", 0, 1), None);
    }
}
