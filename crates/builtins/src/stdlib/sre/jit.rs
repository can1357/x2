//! Translation from validated CPython SRE bytecode into `regex::hir::Hir` and
//! JIT-backed execution with full CPython poll and semantics preservation.
//!
//! Locale-dependent instructions (`LOCALE` case-folding / word boundaries / categories),
//! arbitrary hand-crafted `_sre.compile` code with non-nested `MARK` pairs, or patterns
//! containing constructs that cannot be represented losslessly return `None` from
//! [`compile_sre`] and fall back to the SRE bytecode interpreter.

use std::sync::LazyLock;

use objects::PyResult;
use regex::charset::{CaseFold, CharSet, MAX_CODEPOINT};
use regex::hir::{Assertion, Atom, Dialect, Expr, Hir, UNSET};
use regex::input::Input;
use regex::{CompiledRegex, ExecStop, MatchOptions, MatchResult};
use vm::VmThread;

use super::engine::{Hit, Mode};
use super::{Code, Subject};

/// Cached Unicode category charsets built once per process for SRE category translation.
struct SreCategories {
    uni_digit: CharSet,
    uni_space: CharSet,
    uni_word: CharSet,
    uni_linebreak: CharSet,
}

static SRE_CATS: LazyLock<SreCategories> = LazyLock::new(|| {
    let build = |pred: fn(u32) -> bool| -> CharSet {
        let mut ranges = Vec::new();
        let mut in_run = false;
        let mut start = 0u32;
        for cp in 0..=MAX_CODEPOINT {
            if pred(cp) {
                if !in_run {
                    start = cp;
                    in_run = true;
                }
            } else if in_run {
                ranges.push((start, cp - 1));
                in_run = false;
            }
        }
        if in_run {
            ranges.push((start, MAX_CODEPOINT));
        }
        CharSet::from_ranges(ranges)
    };
    SreCategories {
        uni_digit: build(unicode::isdecimal),
        uni_space: build(unicode::isspace),
        uni_word: build(|c| c == 95 || unicode::isalnum(c)),
        uni_linebreak: build(unicode::is_linebreak),
    }
});

/// Translates a validated SRE bytecode stream into a [`CompiledRegex`], or `None` if it
/// contains locale-sensitive or non-structured opcodes that must remain on the interpreter.
pub(super) fn compile_sre(code: Code<'_>, groups: usize) -> Option<CompiledRegex> {
    // The validated interpreter is iterative. Do not feed arbitrarily large or deeply
    // nested hand-crafted `_sre.compile` programs to the recursive HIR pipeline.
    const MAX_WORDS: usize = 16 * 1024;
    if code.len() > MAX_WORDS || groups > MAX_WORDS {
        return None;
    }
    let root = translate_seq(code, code.entry(), code.len().checked_sub(1)?, 0)?;
    Some(CompiledRegex::from_hir(Hir {
        root,
        captures: groups,
        names: Vec::new(),
        dialect: Dialect::Python,
        track_lastindex: groups > 0,
    }))
}

/// Executes a JIT-compiled SRE pattern with cooperative VM polling.
///
/// Traced calls and mutable exports use a bounded attempt without callbacks. An exhausted
/// budget returns `None` so the ordinary engine can materialize frames or reborrow the export.
#[expect(
    clippy::too_many_arguments,
    reason = "matches engine::run_with_scratch signature"
)]
pub(super) fn run_jit(
    vm: &mut VmThread,
    compiled: &CompiledRegex,
    subject: &Subject,
    start: usize,
    end: usize,
    groups: usize,
    mode: Mode,
    must_advance: bool,
    traced: bool,
) -> Option<PyResult<Option<Hit>>> {
    if !traced && let Err(raised) = vm.service_poll() {
        return Some(Err(raised));
    }
    let opts = MatchOptions {
        anchored: !matches!(mode, Mode::Search),
        fullmatch: matches!(mode, Mode::FullMatch),
        must_advance,
        budget: None,
    };
    let bounded = |input| {
        // The same prefilter and bounded native slice as an ordinary match. Refuse
        // the first poll instead of running Python with trace state or an export borrowed.
        match compiled.exec_with_poll(input, start, end, opts, 4096, || Err(())) {
            ExecStop::Matched(res) => Some(Ok(Some(hit_from_result(res, groups)))),
            ExecStop::NoMatch => Some(Ok(None)),
            ExecStop::Budget { .. } | ExecStop::PollError(()) => None,
        }
    };

    // Only rooted immutable str/bytes storage can stay borrowed across VM polls.
    let input = match subject {
        Subject::Text(s) => {
            if let Some(units) = objects::string::narrow_units(s) {
                Input::Latin1(units)
            } else if let Some(units) = objects::string::ucs2_units(s) {
                Input::Ucs2(units)
            } else {
                Input::Ucs4(objects::string::ucs4_units(s).expect("wide Python str"))
            }
        }
        Subject::Bytes(b) => Input::Latin1(objects::bytes::as_bytes(b)),
        Subject::Export(_) => return bounded(Input::Latin1(subject.narrow(&vm.rt)?)),
    };
    if traced {
        return bounded(input);
    }
    match compiled.exec_with_poll(input, start, end, opts, 4096, || vm.service_poll()) {
        ExecStop::Matched(res) => Some(Ok(Some(hit_from_result(res, groups)))),
        ExecStop::NoMatch => Some(Ok(None)),
        ExecStop::Budget { .. } => None,
        ExecStop::PollError(err) => Some(Err(err)),
    }
}

fn hit_from_result(res: MatchResult, groups: usize) -> Hit {
    let mut marks = if groups == 0 {
        Vec::new()
    } else {
        let mut v = Vec::with_capacity(groups * 2);
        for g in 1..=groups {
            let s = res.captures.get(g * 2).copied().unwrap_or(UNSET);
            let e = res.captures.get(g * 2 + 1).copied().unwrap_or(UNSET);
            v.push((s != UNSET).then_some(s));
            v.push((e != UNSET).then_some(e));
        }
        v
    };
    marks.truncate(groups * 2);
    Hit {
        start: res.start,
        end: res.end,
        marks,
        lastindex: res.lastindex,
    }
}

// ---------------------------------------------------------------------------
// SRE bytecode -> regex::hir::Expr translator
// ---------------------------------------------------------------------------

fn translate_seq(code: Code<'_>, mut pc: usize, end: usize, depth: usize) -> Option<Expr> {
    if depth >= 32 {
        return None;
    }
    let nested = |start, stop| translate_seq(code, start, stop, depth + 1);
    let mut items = Vec::new();
    while pc < end {
        let op = code.get(pc)?;
        match op {
            0 => {
                // FAILURE
                items.push(Expr::Fail);
                pc += 1;
            }
            // Each structured block already excludes its terminator. An early SUCCESS
            // in hand-crafted code exits the current block, not a HIR no-op.
            1 => return None,
            2 => {
                // ANY (except '\n')
                items.push(Expr::Atom(Atom::AnyExceptLf));
                pc += 1;
            }
            3 => {
                // ANY_ALL
                items.push(Expr::Atom(Atom::Any));
                pc += 1;
            }
            4 | 5 => {
                // ASSERT (4) / ASSERT_NOT (5): [op, skip, back, body..., SUCCESS]
                let skip = code.get(pc + 1)? as usize;
                let back = code.get(pc + 2)? as usize;
                let tail = pc + 1 + skip;
                let body = nested(pc + 3, tail - 1)?;
                items.push(Expr::Look {
                    body: Box::new(body),
                    behind: back > 0,
                    negative: op == 5,
                    fixed_back: Some(back),
                });
                pc = tail;
            }
            6 => {
                // AT
                let kind = code.get(pc + 1)?;
                let assertion = match kind {
                    0 | 2 => Assertion::StartText,
                    1 => Assertion::StartLineLf,
                    3 => Assertion::WordBoundaryAscii,
                    4 => Assertion::NotWordBoundaryAscii,
                    5 => Assertion::EndTextOrBeforeFinalNewline,
                    6 => Assertion::EndLineLf,
                    7 => Assertion::EndText,
                    10 => Assertion::WordBoundaryUnicode,
                    11 => Assertion::NotWordBoundaryUnicode,
                    // 8 | 9: LOCALE word boundaries -> stay on interpreter.
                    _ => return None,
                };
                items.push(Expr::Assert(assertion));
                pc += 2;
            }
            7 => {
                // BRANCH: [7, skip1, arm1..., JUMP, ..., skip2, arm2..., JUMP, ..., 0]
                let mut cur = pc + 1;
                let mut branches = Vec::new();
                while code.get(cur)? != 0 {
                    let skip = code.get(cur)? as usize;
                    let next = cur + skip;
                    // Exclude the trailing `JUMP offset` (2 words).
                    branches.push(nested(cur + 1, next - 2)?);
                    cur = next;
                }
                items.push(Expr::Alt(branches));
                pc = cur + 1;
            }
            8 => {
                // CATEGORY
                let kind = code.get(pc + 1)?;
                let atom = translate_category(kind)?;
                items.push(Expr::Atom(atom));
                pc += 2;
            }
            11 | 30 | 38 => {
                // GROUPREF (11), GROUPREF_IGNORE (30, ascii), GROUPREF_UNI_IGNORE (38)
                // (34 is LOCALE -> unsupported)
                let group = code.get(pc + 1)? as usize + 1; // SRE groupref is 0-based for group 1
                let fold = match op {
                    11 => CaseFold::None,
                    30 => CaseFold::Ascii,
                    38 => CaseFold::PythonUnicode,
                    _ => return None,
                };
                items.push(Expr::BackRef {
                    groups: vec![group],
                    fold,
                });
                pc += 2;
            }
            // GROUPREF_EXISTS: the yes-arm may end with a JUMP, but an operand before
            // the else target can also be 15. Leave this control flow to the interpreter.
            12 => return None,
            13 | 31 | 39 => {
                // IN (13), IN_IGNORE (31, ascii), IN_UNI_IGNORE (39)
                // (35 is IN_LOC_IGNORE -> unsupported)
                let skip = code.get(pc + 1)? as usize;
                let tail = pc + 1 + skip;
                let fold = match op {
                    13 => CaseFold::None,
                    31 => CaseFold::Ascii,
                    39 => CaseFold::PythonUnicode,
                    _ => return None,
                };
                let atom = translate_in(code, pc + 2, tail - 1, fold)?;
                items.push(Expr::Atom(atom));
                pc = tail;
            }
            14 => {
                // INFO (hint block; skip)
                let skip = code.get(pc + 1)? as usize;
                pc = pc + 1 + skip;
            }
            15 => {
                // JUMP (only appears inside branches/conditionals; bail if unexpected)
                return None;
            }
            16 | 20 | 32 | 33 | 40 | 41 => {
                // LITERAL (16), NOT_LITERAL (20),
                // LITERAL_IGNORE (32), NOT_LITERAL_IGNORE (33),
                // LITERAL_UNI_IGNORE (40), NOT_LITERAL_UNI_IGNORE (41)
                let atom = translate_unit(code, pc)?;
                items.push(Expr::Atom(atom));
                pc += 2;
            }
            17 => {
                // MARK mark_id: in standard Python `re` bytecode, `MARK (2*g)` and `MARK (2*g+1)`
                // cleanly bracket group `g + 1` at the same sequence nesting level.
                let mark_id = code.get(pc + 1)?;
                if mark_id & 1 != 0 {
                    // Unmatched closing mark -> hand-crafted bytecode; fall back to interpreter.
                    return None;
                }
                let close_mark = mark_id + 1;
                let close_pc = find_matching_mark(code, pc + 2, end, close_mark)?;
                let body = nested(pc + 2, close_pc)?;
                let group_index = (mark_id as usize) / 2 + 1;
                items.push(Expr::Capture {
                    index: group_index,
                    body: Box::new(body),
                });
                pc = close_pc + 2;
            }
            23 | 28 => {
                // REPEAT (23) -> MAX_UNTIL (18) or MIN_UNTIL (19)
                // POSSESSIVE_REPEAT (28) -> SUCCESS (1)
                let skip = code.get(pc + 1)? as usize;
                let min = code.get(pc + 2)?;
                let max = code.get(pc + 3)?;
                let tail = pc + 1 + skip;
                let possessive = op == 28;
                let greedy = possessive || code.get(tail) == Some(18);
                let body = nested(pc + 4, tail)?;
                items.push(Expr::Repeat {
                    body: Box::new(body),
                    min,
                    max,
                    greedy,
                    possessive,
                    clear_first: 0,
                    clear_end: 0,
                });
                pc = tail + 1;
            }
            24 | 26 | 29 => {
                // REPEAT_ONE (24, greedy), MIN_REPEAT_ONE (26, lazy), POSSESSIVE_REPEAT_ONE (29)
                let skip = code.get(pc + 1)? as usize;
                let min = code.get(pc + 2)?;
                let max = code.get(pc + 3)?;
                let tail = pc + 1 + skip;
                // Validation permits arbitrary bytecode in a *_ONE body. Translate
                // only canonical one-atom bodies ending immediately before SUCCESS.
                let unit = pc + 4;
                let width = match code.get(unit)? {
                    2 | 3 => 1,
                    8 | 16 | 20 | 32 | 33 | 40 | 41 => 2,
                    13 | 31 | 39 => 1 + code.get(unit + 1)? as usize,
                    _ => return None,
                };
                if unit + width != tail - 1 {
                    return None;
                }
                let atom = translate_unit(code, unit)?;
                items.push(Expr::RepeatAtom {
                    atom,
                    min,
                    max,
                    greedy: op != 26,
                    possessive: op == 29,
                });
                pc = tail;
            }
            27 => {
                // ATOMIC_GROUP: [27, skip, body..., SUCCESS]
                let skip = code.get(pc + 1)? as usize;
                let tail = pc + 1 + skip;
                let body = nested(pc + 2, tail - 1)?;
                items.push(Expr::Atomic(Box::new(body)));
                pc = tail;
            }
            // Locale-dependent or unknown opcodes fall back to interpreter.
            _ => return None,
        }
    }
    Some(match items.len() {
        0 => Expr::Empty,
        1 => items.pop().expect("len 1"),
        _ => Expr::Concat(items),
    })
}

/// Scans forward at the current sequence nesting depth (skipping over nested blocks) to find
/// `MARK close_mark`. Returns `None` if not found cleanly at this level.
fn find_matching_mark(code: Code<'_>, mut pc: usize, end: usize, close_mark: u32) -> Option<usize> {
    while pc < end {
        let op = code.get(pc)?;
        match op {
            0..=3 => pc += 1,
            6 | 8 | 11 | 16 | 20 | 30 | 32 | 33 | 34 | 36 | 37 | 38 | 40 | 41 => pc += 2,
            17 => {
                if code.get(pc + 1)? == close_mark {
                    return Some(pc);
                }
                pc += 2;
            }
            4 | 5 | 13 | 14 | 24 | 26 | 27 | 29 | 31 | 35 | 39 => {
                let skip = code.get(pc + 1)? as usize;
                pc = pc + 1 + skip;
            }
            23 | 28 => {
                let skip = code.get(pc + 1)? as usize;
                pc = pc + 1 + skip + 1;
            }
            7 => {
                let mut cur = pc + 1;
                while code.get(cur)? != 0 {
                    cur += code.get(cur)? as usize;
                }
                pc = cur + 1;
            }
            _ => return None,
        }
    }
    None
}

fn translate_unit(code: Code<'_>, pc: usize) -> Option<Atom> {
    let op = code.get(pc)?;
    let arg = code.get(pc + 1).unwrap_or(0);
    match op {
        2 => Some(Atom::AnyExceptLf),
        3 => Some(Atom::Any),
        8 => translate_category(arg),
        16 => Some(Atom::Char(arg)),
        20 => Some(Atom::Class {
            set: CharSet::single(arg),
            negated: true,
            fold: CaseFold::None,
        }),
        32 => Some(Atom::CharFold {
            target: arg,
            fold: CaseFold::Ascii,
        }),
        33 => Some(Atom::Class {
            set: CharSet::single(arg),
            negated: true,
            fold: CaseFold::Ascii,
        }),
        40 => Some(Atom::CharFold {
            target: arg,
            fold: CaseFold::PythonUnicode,
        }),
        41 => Some(Atom::Class {
            set: CharSet::single(arg),
            negated: true,
            fold: CaseFold::PythonUnicode,
        }),
        13 | 31 | 39 => {
            let tail = pc + 1 + arg as usize;
            let fold = match op {
                13 => CaseFold::None,
                31 => CaseFold::Ascii,
                39 => CaseFold::PythonUnicode,
                _ => return None,
            };
            translate_in(code, pc + 2, tail - 1, fold)
        }
        _ => None,
    }
}

fn translate_category(kind: u32) -> Option<Atom> {
    let negated = kind & 1 != 0;
    let set = match kind & !1 {
        0 => regex::charset::ascii_digits(),
        2 => regex::charset::ascii_space_set(),
        4 => regex::charset::ascii_word_set(),
        6 => CharSet::single(0x0A),
        10 => SRE_CATS.uni_digit.clone(),
        12 => SRE_CATS.uni_space.clone(),
        14 => SRE_CATS.uni_word.clone(),
        16 => SRE_CATS.uni_linebreak.clone(),
        // 8 = LOCALE word -> stay on interpreter.
        _ => return None,
    };
    Some(Atom::Class {
        set,
        negated,
        fold: CaseFold::None,
    })
}

fn translate_in(code: Code<'_>, mut pc: usize, stop: usize, fold: CaseFold) -> Option<Atom> {
    let mut negate = false;
    let mut ranges: Vec<(u32, u32)> = Vec::new();
    while pc < stop {
        let op = code.get(pc)?;
        pc += 1;
        match op {
            0 => break,
            21 => negate = !negate,
            16 => {
                let c = code.get(pc)?;
                ranges.push((c, c));
                pc += 1;
            }
            22 => {
                let lo = code.get(pc)?;
                let hi = code.get(pc + 1)?;
                ranges.push((lo, hi));
                pc += 2;
            }
            42 => {
                // RANGE_UNI_IGNORE: matches if `lo <= lower(ch) <= hi || lo <= upper(ch) <= hi`.
                // Conservatively bail to interpreter for non-trivial Unicode case ranges so
                // exact CPython `RANGE_UNI_IGNORE` edge cases (e.g. Turkish I / Kelvin K) match 100%.
                return None;
            }
            8 => {
                let kind = code.get(pc)?;
                let Atom::Class { set, negated, .. } = translate_category(kind)? else {
                    return None;
                };
                let eff = if negated {
                    set.complement(MAX_CODEPOINT)
                } else {
                    set
                };
                ranges.extend_from_slice(eff.ranges());
                pc += 1;
            }
            9 => {
                // CHARSET: 8 u32 words (256 bits).
                for w in 0..8 {
                    let mut bits = code.get(pc + w)?;
                    while bits != 0 {
                        let bit = bits.trailing_zeros();
                        let ch = (w as u32) * 32 + bit;
                        ranges.push((ch, ch));
                        bits &= bits - 1;
                    }
                }
                pc += 8;
            }
            10 => {
                // BIGCHARSET: [blocks, 64 index words (256 bytes), blocks * 8 data words].
                let blocks = code.get(pc)? as usize;
                pc += 1;
                let idx_base = pc;
                let data_base = pc + 64;
                for high in 0..256usize {
                    let packed = code.get(idx_base + high / 4)?;
                    let shift = if cfg!(target_endian = "little") {
                        high % 4
                    } else {
                        3 - high % 4
                    } * 8;
                    let block = ((packed >> shift) & 255) as usize;
                    if block >= blocks {
                        return None;
                    }
                    for w in 0..8usize {
                        let mut bits = code.get(data_base + block * 8 + w)?;
                        while bits != 0 {
                            let bit = bits.trailing_zeros();
                            let ch = ((high as u32) << 8) | ((w as u32) * 32 + bit);
                            ranges.push((ch, ch));
                            bits &= bits - 1;
                        }
                    }
                }
                pc += 64 + blocks * 8;
            }
            _ => return None,
        }
    }
    Some(Atom::Class {
        set: CharSet::from_ranges(ranges),
        negated: negate,
        fold,
    })
}
