//! Comprehensive tests for `crates/regex`:
//! - Rust regex API (literals, classes, quantifiers, captures, named groups, alternations,
//!   backrefs, lookarounds, atomic groups, possessive quantifiers, Unicode, bytes).
//! - Differential testing: native JIT vs memoized interpreter across 1-byte, 2-byte, and
//!   4-byte encodings, plus Python and JavaScript dialect edge cases.
//! - Native Lazy-DFA + JIT DFA kernel testing.
//! - `ReDoS` / catastrophic backtracking immunity tests (guaranteed linear/polynomial time).
//! - Cross-architecture disassembly verification for BOTH `AArch64` (`arm64`) and x86-64 (`x64`).
//! - Multi-threaded execution of shared `CompiledRegex` / `Regex`.

#![allow(
    clippy::invalid_regex,
    reason = "Clippy checks the crates.io regex grammar, which does not support this engine's backreferences or lookaround"
)]
#[cfg(not(target_family = "wasm"))]
use std::{sync::Arc, thread};

use regex::hir::Dialect;
use regex::input::Input;
#[cfg(not(target_family = "wasm"))]
use regex::jit::{
    CharWidth, JitStatus, TargetArch, compile_dfa_kernel, compile_matcher, disassemble,
};
use regex::{BytesRegex, CompiledRegex, ExecStop, MatchOptions, Regex, RegexBuilder};

/// A pattern as its front end builds it: cold, answering from the interpreter first.
fn cold_with_dialect(pattern: &str, dialect: Dialect) -> CompiledRegex {
    let mut hir = regex::parser::parse(pattern, regex::parser::ParseFlags::new()).expect("parse");
    hir.dialect = dialect;
    hir.track_lastindex = matches!(dialect, Dialect::Python);
    CompiledRegex::from_hir(hir)
}

/// A pattern whose lazy DFA and JIT are in use from its first match, so the tests below
/// exercise those tiers.
fn compile_with_dialect(pattern: &str, dialect: Dialect) -> CompiledRegex {
    let compiled = cold_with_dialect(pattern, dialect);
    compiled.warmup().warm_up();
    compiled
}

#[test]
fn cold_patterns_use_the_interpreter_until_their_work_pays_for_the_compiled_tier() {
    let span = |m: Option<regex::MatchResult>| m.map(|m| (m.start, m.end));
    let opts = MatchOptions::default();
    let short = b"xxabababc";
    let input = Input::Latin1(short);
    let re = cold_with_dialect(r"(a|b)*c", Dialect::Rust);
    assert_eq!(span(re.exec(input, 0, short.len(), opts)), Some((2, 9)));
    assert!(!re.warmup().is_warm());
    #[cfg(not(target_family = "wasm"))]
    assert!(re.try_exec_jit_slice(input, 0, short.len(), opts).is_none());
    // The same answers while the interpreter's steps add up, and after.
    for _ in 0..10_000 {
        if re.warmup().is_warm() {
            break;
        }
        assert_eq!(span(re.exec(input, 0, short.len(), opts)), Some((2, 9)));
    }
    assert!(re.warmup().is_warm());
    assert_eq!(span(re.exec(input, 0, short.len(), opts)), Some((2, 9)));
    #[cfg(not(target_family = "wasm"))]
    assert!(re.try_exec_jit_slice(input, 0, short.len(), opts).is_some());

    // One search long enough to pay for the compiled tier prepares it before running. The
    // subject holds every byte a match needs (one required-byte scan cannot reject it), not
    // in order.
    let mut long = b"ab".repeat(regex::tier::LONG_SEARCH / 2);
    long.extend_from_slice(b"dcx");
    let fresh = cold_with_dialect(r"(a|b)*cd", Dialect::Rust);
    assert!(fresh.exec(Input::Latin1(&long), 0, long.len(), opts).is_none());
    assert!(fresh.warmup().is_warm());
    // An anchored match over as long a span, failing at once, does not.
    long.reverse();
    let anchored = cold_with_dialect(r"(a|b)*cd", Dialect::Rust);
    let at_start = MatchOptions { anchored: true, ..opts };
    assert!(anchored.exec(Input::Latin1(&long), 0, long.len(), at_start).is_none());
    assert!(!anchored.warmup().is_warm());
}

#[test]
fn rust_api_basics() {
    let re = Regex::new(r"(\w+)=(\d+)").unwrap();
    assert!(re.is_match("foo=42"));
    assert!(!re.is_match("foo=bar"));

    let m = re.find("  alpha=123 beta=456 ").unwrap();
    assert_eq!(m.as_str(), "alpha=123");
    assert_eq!(m.start(), 2);
    assert_eq!(m.end(), 11);

    let caps = re.captures("  alpha=123 beta=456 ").unwrap();
    assert_eq!(caps.get(0).unwrap().as_str(), "alpha=123");
    assert_eq!(caps.get(1).unwrap().as_str(), "alpha");
    assert_eq!(caps.get(2).unwrap().as_str(), "123");

    let all: Vec<&str> = re.find_iter("a=1 b=22 c=333").map(|m| m.as_str()).collect();
    assert_eq!(all, vec!["a=1", "b=22", "c=333"]);
}

#[test]
fn named_captures_and_replace() {
    let re = Regex::new(r"(?P<year>\d{4})-(?P<month>\d{2})-(?P<day>\d{2})").unwrap();
    let caps = re.captures("date: 2026-11-23!").unwrap();
    assert_eq!(caps.name("year").unwrap().as_str(), "2026");
    assert_eq!(caps.name("month").unwrap().as_str(), "11");
    assert_eq!(caps.name("day").unwrap().as_str(), "23");

    assert_eq!(
        re.replace_all("2026-11-23 and 2025-01-02", "DATE"),
        "DATE and DATE"
    );
    assert_eq!(
        re.replace("2026-11-23 and 2025-01-02", "DATE"),
        "DATE and 2025-01-02"
    );
}

#[test]
fn bytes_regex_and_alternations() {
    let dna = BytesRegex::new(r"agggtaaa|tttaccct").unwrap();
    let hay = b"xxxxagggtaaayyyytttaccctzzzz";
    let matches: Vec<(usize, usize)> = dna.find_iter(hay).map(|m| (m.start(), m.end())).collect();
    assert_eq!(matches, vec![(4, 12), (16, 24)]);

    let variant = BytesRegex::new(r"[cgt]gggtaaa|tttaccc[acg]").unwrap();
    let hay2 = b"aaacgggtaaabbbtttacccgccc";
    let m2: Vec<&[u8]> = variant.find_iter(hay2).map(|m| m.as_bytes()).collect();
    assert_eq!(m2, vec![&b"cgggtaaa"[..], &b"tttacccg"[..]]);
}

#[test]
fn bulk_byte_spans_match_interpreter_at_block_edges() {
    // Overlaps in the same SIMD block, across adjacent blocks, and in the scalar
    // tail. The capture-bearing and empty alternatives exercise native/fallback
    // progression rather than an exact filter.
    let haystack = b"aaaaaaaaaaaaaaabbbaaaaaaaaabbaaaaaaaaaaaabbabacaba\xffbbb";
    for pattern in ["a", "[ab]", "[abc]", "[a-f]", "aaa", "aba|baa", "a[ab]a|ba[ab]",
                    "(a+)|(bb)", "a*?", "^a+b", "z", "a[^b]*b", "a[^a][^a]*a",
                    "b[^a]{2,}?a", "b[^ab]*a", "a[^b]{1,2}b", "[ab]+", "[^a]+", "a+"] {
        let re = compile_with_dialect(pattern, Dialect::JavaScript);
        for end in [0, 1, 15, 16, 17, 31, 32, 33, haystack.len()] {
            for sticky in [false, true] {
                let bytes = &haystack[..end];
                let mut actual = Vec::new();
                re.for_each_latin1_span(bytes, sticky, |a, b| actual.push((a, b)));
                let mut expected = Vec::new();
                let mut pos = 0;
                let opts = MatchOptions { anchored: sticky, ..MatchOptions::default() };
                while pos <= end {
                    let Some(m) = re.exec_interp(Input::Latin1(bytes), pos, end, opts) else { break };
                    expected.push((m.start, m.end));
                    pos = m.end + usize::from(m.start == m.end);
                }
                assert_eq!(actual, expected, "{pattern} end={end} sticky={sticky}");
            }
        }
    }
}

#[test]
fn unit_lookaround_spans_match_interpreter() {
    // One unit between one-unit lookarounds: at both ends of the subject, with negative
    // looks, classes, case folding and adjacent candidates. Other shapes decline.
    let subjects: [&[u8]; 12] = [
        b"", b".", b"1.2", b".1", b"1.", b"1..2", b"1.2.3.4", b"a.B", b"a,B", b"\xe9.1", b"aAbBab",
        b"x1.2yyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyy3.4",
    ];
    for pattern in [r"(?<=\d)\.(?=\d)", r"(?<!\d)\.(?=\d)", r"(?<=\d)\.(?!\d)", r"(?<!\d)\.(?!\d)",
                    r"(?<=\d)\.", r"\.(?=\d)", r"(?<=[a-z])[.,](?=[A-Z])", r"(?i)(?<=a)b", r"(?<=\.)\.",
                    r"(?<=[^a])b"] {
        let re = compile_with_dialect(pattern, Dialect::JavaScript);
        for bytes in subjects {
            let mut actual = Vec::new();
            assert!(re.for_each_unit_span(bytes, |a, b| actual.push((a, b))), "{pattern}");
            let mut expected = Vec::new();
            let mut pos = 0;
            while pos <= bytes.len() {
                let Some(m) = re.exec_interp(Input::Latin1(bytes), pos, bytes.len(), MatchOptions::default())
                else {
                    break;
                };
                expected.push((m.start, m.end));
                pos = m.end + usize::from(m.start == m.end);
            }
            assert_eq!(actual, expected, "{pattern} on {bytes:?}");
        }
    }
    for pattern in [r"\d\.", r"(?<=\d\d)\.", r"(\.)(?=\d)", r"(?<=\d)\.+", r"^\.(?=\d)"] {
        let re = compile_with_dialect(pattern, Dialect::JavaScript);
        assert!(!re.for_each_unit_span(b"1.2", |_, _| ()), "{pattern}");
    }
}

#[test]
fn quantifiers_greedy_lazy_possessive_and_atomic() {
    let greedy = Regex::new(r"<.*>").unwrap();
    assert_eq!(greedy.find("<a><b>").unwrap().as_str(), "<a><b>");

    let lazy = Regex::new(r"<.*?>").unwrap();
    assert_eq!(lazy.find("<a><b>").unwrap().as_str(), "<a>");

    let negated = Regex::new(r"<[^>]*>").unwrap();
    let all: Vec<&str> = negated.find_iter("<a><b><c>").map(|m| m.as_str()).collect();
    assert_eq!(all, vec!["<a>", "<b>", "<c>"]);

    // Possessive quantifier fails instead of giving back 'a'.
    let poss = Regex::new(r"a++a").unwrap();
    assert!(!poss.is_match("aaaa"));
    let non_poss = Regex::new(r"a+a").unwrap();
    assert!(non_poss.is_match("aaaa"));

    // Atomic group commits first matching alternative.
    let atomic = Regex::new(r"(?>a|ab)c").unwrap();
    assert!(atomic.is_match("ac"));
    assert!(!atomic.is_match("abc"));
}

#[test]
fn lookarounds_and_backreferences() {
    let la = Regex::new(r"foo(?=bar)").unwrap();
    assert_eq!(la.find("foobar").unwrap().as_str(), "foo");
    assert!(la.find("foobaz").is_none());

    let nla = Regex::new(r"foo(?!bar)").unwrap();
    assert!(nla.find("foobar").is_none());
    assert_eq!(nla.find("foobaz").unwrap().as_str(), "foo");

    let lb = Regex::new(r"(?<=foo)bar").unwrap();
    assert_eq!(lb.find("foobar").unwrap().as_str(), "bar");
    assert!(lb.find("bazbar").is_none());

    let nlb = Regex::new(r"(?<!foo)bar").unwrap();
    assert!(nlb.find("foobar").is_none());
    assert_eq!(nlb.find("bazbar").unwrap().as_str(), "bar");

    let backref = Regex::new(r"(\w+)\s+\1").unwrap();
    assert_eq!(
        backref.find("the quick quick fox").unwrap().as_str(),
        "quick quick"
    );
    assert!(backref.find("the quick brown fox").is_none());

    // Lookahead capturing group survives on positive lookahead, undone on negative lookahead.
    let la_cap = Regex::new(r"(?=(a+))a+b").unwrap();
    let caps = la_cap.captures("aaab").unwrap();
    assert_eq!(caps.get(1).unwrap().as_str(), "aaa");
}

#[test]
fn flags_multiline_dotall_case_insensitive() {
    let ci = RegexBuilder::new(r"hello\s+world")
        .case_insensitive(true)
        .build()
        .unwrap();
    assert!(ci.is_match("HeLLo   WoRlD"));

    let ml = RegexBuilder::new(r"^\w+$")
        .multi_line(true)
        .build()
        .unwrap();
    let lines: Vec<&str> = ml
        .find_iter("one\ntwo\nthree")
        .map(|m| m.as_str())
        .collect();
    assert_eq!(lines, vec!["one", "two", "three"]);

    let dotall = RegexBuilder::new(r"a.b")
        .dot_matches_new_line(true)
        .build()
        .unwrap();
    assert!(dotall.is_match("a\nb"));
}

#[test]
fn differential_tiered_vs_interpreter_all_widths() {
    let patterns = [
        r"abc",
        r"a+b+c+",
        r"a*?b",
        r"(a|ab)c",
        r"(a|ab)+c",
        r"(foo|bar|baz)\d{1,3}",
        r"^start.*end$",
        r"\bword\b",
        r"(?i)aBc[x-z]+",
        r"<[^>]*>",
        r"(?>a|ab)c",
        r"([a-z]+)=\1",
        r"foo(?=bar)bar",
        r"foo(?!baz)bar",
        r"(a?){3}a{3}",
        r"(z)((a+)?(b+)?(c))*",
    ];
    let inputs = [
        "",
        "abc",
        "aaabbbccc",
        "ab",
        "ac",
        "aabc",
        "foo12 bar345 baz7",
        "start middle end",
        "a word here",
        "notaword",
        "AbCxYz",
        "<a><b><c>",
        "key=key other=nope",
        "foobar foobaz",
        "aaa",
        "zaacbbbcac",
    ];

    for pat in patterns {
        let compiled = compile_with_dialect(pat, Dialect::Rust);
        for &text in &inputs {
            let opts = MatchOptions::default();

            // 1-byte Latin1.
            let interp_res =
                compiled.exec_interp(Input::Latin1(text.as_bytes()), 0, text.len(), opts);
            let tiered_res = compiled.exec(Input::Latin1(text.as_bytes()), 0, text.len(), opts);
            assert_eq!(
                tiered_res.as_ref().map(|r| (r.start, r.end, &r.captures)),
                interp_res.as_ref().map(|r| (r.start, r.end, &r.captures)),
                "1-byte mismatch for /{pat}/ on {text:?}"
            );

            // 2-byte UCS-2.
            let u16s: Vec<u16> = text.encode_utf16().collect();
            let interp_2 = compiled.exec_interp(Input::Ucs2(&u16s), 0, u16s.len(), opts);
            let tiered_2 = compiled.exec(Input::Ucs2(&u16s), 0, u16s.len(), opts);
            assert_eq!(
                tiered_2.as_ref().map(|r| (r.start, r.end, &r.captures)),
                interp_2.as_ref().map(|r| (r.start, r.end, &r.captures)),
                "2-byte mismatch for /{pat}/ on {text:?}"
            );

            // 4-byte UCS-4.
            let u32s: Vec<u32> = text.chars().map(u32::from).collect();
            let interp_4 = compiled.exec_interp(Input::Ucs4(&u32s), 0, u32s.len(), opts);
            let tiered_4 = compiled.exec(Input::Ucs4(&u32s), 0, u32s.len(), opts);
            assert_eq!(
                tiered_4.as_ref().map(|r| (r.start, r.end, &r.captures)),
                interp_4.as_ref().map(|r| (r.start, r.end, &r.captures)),
                "4-byte mismatch for /{pat}/ on {text:?}"
            );
        }
    }
}

#[test]
fn polling_and_budgeted_execution() {
    let compiled = compile_with_dialect(r"^(a+)\1$", Dialect::Python);
    let subject = [u32::from(b'a'); 128];
    let input = Input::Ucs4(&subject);
    let opts = MatchOptions::default();
    let bounded = MatchOptions {
        budget: Some(10),
        ..opts
    };

    assert_eq!(
        compiled.exec_with_budget(input, 0, subject.len(), bounded),
        ExecStop::Budget { resume_pos: 0 },
    );
    assert_eq!(
        compiled.exec_with_poll(input, 0, subject.len(), opts, 10, || Err("interrupt")),
        ExecStop::PollError("interrupt"),
    );
    let ExecStop::Matched(result) =
        compiled.exec_with_poll::<()>(input, 0, subject.len(), opts, 10, || Ok(()))
    else {
        panic!("expected a match after continuing past polls");
    };
    assert_eq!(result.captures, [0, 128, 0, 64]);
    assert_eq!(result.lastindex, Some(1));
}

/// A search into the caller's registers agrees with the allocating one from every engine: the
/// native matcher, a prefilter's whole match, and the interpreter after a native bailout, which
/// leaves no trace of the abandoned attempt in a group that took no part.
#[test]
fn polled_search_into_registers_matches_the_allocating_one() {
    use regex::SlotStop;
    use regex::hir::UNSET;
    let cases: [(&str, &[u8]); 5] = [
        (r"(\w+)@(\w+)?\.com", b"to user@.com now"),
        (r"[aeiou]", b"the quick brown fox"),
        (r"(a+)(b)?\1c", b"xxaaaaaaaaaaaaaaaac"),
        (r"(a)|(b)|(c)", b"zzc"),
        (r"(x)(y)", b"no match here"),
    ];
    for (pattern, subject) in cases {
        for warm in [false, true] {
            let re = if warm { compile_with_dialect(pattern, Dialect::Python) } else { cold_with_dialect(pattern, Dialect::Python) };
            let input = Input::Latin1(subject);
            let opts = MatchOptions::default();
            // An interval of one step makes the native attempt bail out to the interpreter.
            for interval in [4096, 1] {
                let want = match re.exec_with_poll(input, 0, subject.len(), opts, interval, || Ok::<(), ()>(())) {
                    ExecStop::Matched(m) => Some((m.captures, m.lastindex)),
                    _ => None,
                };
                let mut registers = [7; 12];
                let got = match re.exec_with_poll_in(input, 0, subject.len(), opts, interval, || Ok::<(), ()>(()), &mut registers) {
                    SlotStop::Matched { lastindex } => Some(lastindex),
                    _ => None,
                };
                let what = format!("{pattern} on {subject:?}, warm {warm}, interval {interval}");
                assert_eq!(got, want.as_ref().map(|(_, lastindex)| *lastindex), "{what}");
                if let Some((captures, _)) = want {
                    assert_eq!(registers[..captures.len()], captures[..], "{what}");
                    assert!(registers[captures.len()..].iter().all(|&slot| slot == UNSET), "{what}");
                }
            }
        }
    }
    let re = compile_with_dialect(r"^(a+)\1$", Dialect::Python);
    let subject = [u32::from(b'a'); 128];
    let mut registers = [0; 4];
    assert_eq!(
        re.exec_with_poll_in(Input::Ucs4(&subject), 0, subject.len(), MatchOptions::default(), 10, || Err("interrupt"), &mut registers),
        SlotStop::PollError("interrupt"),
    );
}

#[test]
fn long_wide_atom_run_preserves_poll_and_budget_boundaries() {
    let re = compile_with_dialect("[a-z]+", Dialect::JavaScript);
    let start = 32_768;
    let mut units = vec![0x1234; start];
    units.extend([u16::from(b'a'), u16::from(b'z'), 0x1234]);
    let input = Input::Ucs2(&units);
    let opts = MatchOptions::default();
    assert_eq!(re.exec(input, 0, units.len(), opts).unwrap().captures, [start, start + 2]);
    assert!(re.exec(input, 0, units.len(), MatchOptions { anchored: true, ..opts }).is_none());
    assert_eq!(re.exec_with_poll(input, 0, units.len(), opts, 8, || Err("stop")), ExecStop::PollError("stop"));
    assert!(matches!(re.exec_with_budget(input, 0, units.len(), MatchOptions { budget: Some(8), ..opts }),
        ExecStop::Budget { .. }));

    // A wide subject can skip the ASCII prefix in one pass, but not during a polled search.
    let mut points = vec![u32::from(b' '); 1_024];
    points.extend([0x1f680, u32::from(b'a')]);
    let wide = regex::input::WideUnits::new(&points, points.len() + 1, 1_024, false);
    assert_eq!(
        re.exec_with_poll(Input::Wide(&wide), 0, wide.len(), opts, 100, || Err("stop")),
        ExecStop::PollError("stop"),
    );
}

#[test]
fn redos_immunity_catastrophic_patterns() {
    // Classic exponential backtracking patterns must finish in milliseconds, never hang!
    let evil = Regex::new(r"^(a+)+b$").unwrap();
    let bad_input = format!("{}c", "a".repeat(500));
    assert!(!evil.is_match(&bad_input));
    assert!(evil.find(&bad_input).is_none());

    let evil2 = Regex::new(r"(a|aa)+b").unwrap();
    assert!(evil2.captures(&bad_input).is_none());

    // Matching case still finds exact captures!
    let good_input = format!("{}b", "a".repeat(40));
    let caps = evil.captures(&good_input).unwrap();
    assert_eq!(caps.get(0).unwrap().as_str(), good_input);
    assert_eq!(caps.get(1).unwrap().as_str(), "a".repeat(40));
}

#[test]
fn lazy_dfa() {
    let hir = regex::parser::parse(r"[a-z]+_[0-9]+", regex::parser::ParseFlags::new()).unwrap();
    let dfa = regex::dfa::LazyDfa::compile(&hir, false).expect("DFA eligible");
    let check_search = || {
        let text = b"--- hello_42 world_99 ---";
        // Earliest match end is right after `"hello_4"` (index 11).
        assert_eq!(dfa.first_match_end(text, 0, text.len()), Some(11));
        assert_eq!(dfa.first_match_end(b"no match here!", 0, 14), None);
    };
    check_search();

    #[cfg(not(target_family = "wasm"))]
    {
        assert!(dfa.compile_jit_now(), "host DFA JIT kernel compiled");
        check_search();
    }
}

#[test]
#[cfg(not(target_family = "wasm"))]
fn cross_arch_dfa_codegen_and_disassembly() {
    let hir = regex::parser::parse(r"[a-z]+_[0-9]+", regex::parser::ParseFlags::new()).unwrap();
    let dfa = regex::dfa::LazyDfa::compile(&hir, false).expect("DFA eligible");
    let snap = dfa.build_snapshot(32);
    for arch in [TargetArch::Arm64, TargetArch::X64] {
        let code = compile_dfa_kernel(&snap, arch).expect("compile DFA kernel");
        assert!(!code.is_empty());
        let asm = disassemble(&code, arch);
        assert!(
            !asm.contains(".byte"),
            "undecodable bytes in {arch:?} DFA asm:\n{asm}"
        );
        assert!(
            !asm.contains(".word"),
            "undecodable words in {arch:?} DFA asm:\n{asm}"
        );
    }
}

#[test]
#[cfg(not(target_family = "wasm"))]
fn cross_arch_matcher_codegen_and_disassembly() {
    let patterns = [
        r"agggtaaa|tttaccct",
        r"([a-zA-Z0-9_]+)=([0-9]+)",
        r"(?i)hello[0-9]+",
        r"(a|ab)+c",
        r"(?>a|ab)c",
        r"foo(?=bar)",
        r"([a-z]+)\1",
    ];
    for pat in patterns {
        let hir = regex::parser::parse(pat, regex::parser::ParseFlags::new()).unwrap();
        for width in [CharWidth::One, CharWidth::Two, CharWidth::Four] {
            for arch in [TargetArch::Arm64, TargetArch::X64] {
                let artifact = compile_matcher(&hir, width, arch)
                    .unwrap_or_else(|e| panic!("failed {pat} {width:?} {arch:?}: {e:?}"));
                assert!(!artifact.code.is_empty());
                let asm = disassemble(&artifact.code, arch);
                assert!(
                    !asm.contains(".byte") && !asm.contains(".word"),
                    "undecodable instruction in {pat} {width:?} {arch:?}:\n{asm}"
                );
            }
        }
    }
}

#[test]
#[cfg(not(target_family = "wasm"))]
fn multithreaded_shared_regex() {
    let re = Arc::new(Regex::new(r"(?P<k>[a-z]+):(?P<v>\d+)").unwrap());
    let handles: Vec<_> = (0..4)
        .map(|tid| {
            let re = Arc::clone(&re);
            thread::spawn(move || {
                let text = format!("item{tid} key:{val} end", val = tid * 100 + 7);
                for _ in 0..200 {
                    let caps = re.captures(&text).unwrap();
                    assert_eq!(caps.name("k").unwrap().as_str(), "key");
                    assert_eq!(
                        caps.name("v").unwrap().as_str(),
                        format!("{}", tid * 100 + 7)
                    );
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
}

#[test]
#[cfg(not(target_family = "wasm"))]
fn jit_budget_bail_and_resume() {
    let compiled = compile_with_dialect(r"(a|b)*c", Dialect::Rust);
    let hay = "a".repeat(200);
    let opts = MatchOptions {
        anchored: false,
        fullmatch: false,
        must_advance: false,
        budget: Some(10),
    };
    let slice = compiled.try_exec_jit_slice(Input::Latin1(hay.as_bytes()), 0, hay.len(), opts);
    assert!(matches!(slice, Some((JitStatus::Bail, None, _))));
    // Full exec still completes cleanly via fallback.
    assert!(
        compiled
            .exec(
                Input::Latin1(hay.as_bytes()),
                0,
                hay.len(),
                MatchOptions::default()
            )
            .is_none()
    );
}

/// One shared program's lazy DFA grows its tables while four threads search it at once: every
/// answer is the one a fresh program gives on one thread.
#[test]
#[cfg(not(target_family = "wasm"))]
fn multithreaded_shared_lazy_dfa() {
    const PATTERN: &str = r"[a-c]+x[0-9]{2,3}y|z+q|\bw[a-f]{3,}\b";
    let texts: Vec<String> = (0..96)
        .map(|i| {
            let digits = "0123456789".repeat(1 + i % 3);
            format!("{} abcx{}y zz{}q wabcdef{} tail", &digits[..i % 7], &digits[..2 + i % 3], "z".repeat(i % 4), i % 5)
        })
        .collect();
    let expected: Vec<bool> = texts.iter().map(|text| Regex::new(PATTERN).unwrap().is_match(text)).collect();
    let re = Arc::new(Regex::new(PATTERN).unwrap());
    let texts = Arc::new(texts);
    let expected = Arc::new(expected);
    let handles: Vec<_> = (0..4)
        .map(|tid| {
            let (re, texts, expected) = (Arc::clone(&re), Arc::clone(&texts), Arc::clone(&expected));
            thread::spawn(move || {
                for round in 0..200 {
                    let offset = (tid * 17 + round) % texts.len();
                    for k in 0..texts.len() {
                        let at = (offset + k) % texts.len();
                        assert_eq!(re.is_match(&texts[at]), expected[at], "text {at}");
                    }
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
}

/// Each lazy single-atom repeat in `expr`, in order: `true` if it is still lazy.
fn lazy_repeats(expr: &regex::hir::Expr, out: &mut Vec<bool>) {
    use regex::hir::Expr;
    match expr {
        Expr::RepeatAtom { greedy, .. } => out.push(!greedy),
        Expr::Concat(items) | Expr::Alt(items) => items.iter().for_each(|item| lazy_repeats(item, out)),
        Expr::Capture { body, .. } | Expr::Repeat { body, .. } | Expr::Atomic(body) | Expr::Look { body, .. } => {
            lazy_repeats(body, out);
        }
        Expr::GroupExists { yes, no, .. } => {
            lazy_repeats(yes, out);
            lazy_repeats(no, out);
        }
        _ => {}
    }
}

/// A lazy run whose continuation can only begin where the run ends turns greedy; every
/// match and capture equals the still-lazy reference's (`(?=[\s\S])` before the
/// continuation hides it from the rewrite without changing what matches), in every tier.
#[test]
fn lazy_runs_with_one_possible_stop_match_as_greedy_ones() {
    let cases = [
        (
            r"^( {0,3})([*+-])(?:[ \t]+|(?=\n|$))(.*?)(?:\n|$)$",
            r"^( {0,3})([*+-])(?:[ \t]+|(?=\n|$))(.*?)(?=[\s\S]|$)(?:\n|$)$",
        ),
        (r"a(x*?)y", r"a(x*?)(?=[\s\S])y"),
        (r"(\d{2,5}?)(?:px|em|$)", r"(\d{2,5}?)(?=[\s\S]|$)(?:px|em|$)"),
        (r"(?m)^(.*?)$", r"(?m)^(.*?)(?=[\s\S]|$)$"),
        (r"<([^>]*?)>", r"<([^>]*?)(?=[\s\S])>"),
    ];
    let subjects: [&[u8]; 12] = [
        b"- item text here\n", b"- item\nnext\n", b"   * x", b"* ", b"-\n", b"axxxy", b"axxx",
        b"12px 3456em 7", b"99999999px", b"line one\nline two", b"<a><b c>d>", b"",
    ];
    for (pattern, reference) in cases {
        for dialect in [Dialect::Rust, Dialect::Python, Dialect::JavaScript] {
            let settled = compile_with_dialect(pattern, dialect);
            let lazy = compile_with_dialect(reference, dialect);
            let mut flags = Vec::new();
            lazy_repeats(&settled.hir().root, &mut flags);
            assert!(flags.iter().all(|lazy| !lazy), "{pattern}: {flags:?}");
            let mut kept = Vec::new();
            lazy_repeats(&lazy.hir().root, &mut kept);
            assert!(kept.contains(&true), "{reference} lost its lazy repeat");
            for subject in subjects {
                for start in 0..=subject.len() {
                    let opts = MatchOptions::default();
                    let input = Input::Latin1(subject);
                    let want = lazy.exec_interp(input, start, subject.len(), opts).map(|m| m.captures);
                    let interp = settled.exec_interp(input, start, subject.len(), opts).map(|m| m.captures);
                    let tiered = settled.exec(input, start, subject.len(), opts).map(|m| m.captures);
                    assert_eq!(interp, want, "{pattern} on {subject:?} from {start}");
                    assert_eq!(tiered, want, "{pattern} (tiered) on {subject:?} from {start}");
                }
            }
        }
    }
    // A continuation the run's characters can begin stays lazy: `b` is in `.`.
    let open = compile_with_dialect(r"a.*?b", Dialect::Rust);
    let mut flags = Vec::new();
    lazy_repeats(&open.hir().root, &mut flags);
    assert_eq!(flags, [true]);
    let span = open.exec(Input::Latin1(b"axbxb"), 0, 5, MatchOptions::default()).map(|m| (m.start, m.end));
    assert_eq!(span, Some((0, 3)));
    // So does a run at the end of the pattern, which stops as early as it can.
    let last = compile_with_dialect(r"a(x*?)", Dialect::Rust);
    flags.clear();
    lazy_repeats(&last.hir().root, &mut flags);
    assert_eq!(flags, [true]);
    // And one inside a lookbehind, which JavaScript matches right to left.
    let behind = compile_with_dialect(r"(?<=(x*?)y)z", Dialect::JavaScript);
    flags.clear();
    lazy_repeats(&behind.hir().root, &mut flags);
    assert_eq!(flags, [true]);
}

/// A search tried only at one start (sticky, or a start-anchored pattern) whose first byte no
/// match can begin with returns no match from every entry, cold or warm, and agrees with the
/// interpreter everywhere else, including patterns that can match empty.
#[test]
fn single_start_searches_reject_by_first_byte_in_every_entry() {
    let patterns = [r"^[a-z]+\d", r"ab|cd", r"^( {0,3})([*+-]|\d{1,9}[.)])", r"(?:x|)y?", r"\bword", r"(?<=a)b", r"^"];
    let subjects: [&[u8]; 7] = [b"abc1", b"cdab", b"  - item", b"12. x", b"word word", b"ab", b""];
    for pattern in patterns {
        for warm in [false, true] {
            let re = if warm { compile_with_dialect(pattern, Dialect::JavaScript) } else { cold_with_dialect(pattern, Dialect::JavaScript) };
            for subject in subjects {
                let input = Input::Latin1(subject);
                let end = subject.len();
                for start in 0..=end {
                    for anchored in [false, true] {
                        let opts = MatchOptions { anchored, ..MatchOptions::default() };
                        let want = re.exec_interp(input, start, end, opts).map(|m| m.captures);
                        let what = format!("{pattern} on {subject:?} from {start}, anchored {anchored}, warm {warm}");
                        assert_eq!(re.exec_latin1(subject, start, anchored).map(|m| m.captures), want, "{what}");
                        assert_eq!(re.exec(input, start, end, opts).map(|m| m.captures), want, "{what}");
                        assert_eq!(re.is_match_in(input, start, end, opts), want.is_some(), "{what}");
                        let polled = match re.exec_with_poll(input, start, end, opts, 4096, || Ok::<(), ()>(())) {
                            ExecStop::Matched(m) => Some(m.captures),
                            _ => None,
                        };
                        assert_eq!(polled, want, "{what}");
                        if re.rejects_start(input, start, anchored) {
                            assert!(want.is_none(), "{what}: rejected a matching start");
                        }
                    }
                }
            }
        }
    }
}

/// A view whose cursor starts where a search starts reads the same units as a fresh one,
/// before, inside and after each pair, and from either side of the cursor.
#[test]
fn a_seeded_view_cursor_reads_like_a_fresh_one() {
    use regex::input::WideUnits;
    let points: Vec<u32> = (0..60).map(|i| if i % 9 == 4 { 0x1F600 + i } else { 0x61 + i % 26 }).collect();
    let units: Vec<u16> = points.iter().flat_map(|&cp| {
        let mut buf = [0; 2];
        char::from_u32(cp).expect("scalar").encode_utf16(&mut buf).to_vec()
    }).collect();
    let first = points.iter().position(|&cp| cp > 0xFFFF).expect("an astral");
    for (point, offset) in [(4, 4), (13, 14), (40, 44), (59, 66)] {
        assert_eq!(units.len(), points.len() + points.iter().filter(|&&cp| cp > 0xFFFF).count());
        let view = WideUnits::new(&points, units.len(), first, false).with_cursor(point, offset);
        for pos in (0..units.len()).rev().chain(0..units.len()) {
            assert_eq!(view.unit(pos), u32::from(units[pos]), "cursor {point}/{offset} at {pos}");
        }
    }
}

/// A search that may begin anywhere rejects a one-byte subject holding none of the bytes one
/// of which every match consumes, and a whole-match filter answers by itself: both agree with
/// the interpreter in every entry, from every start, over alternations with assertion arms,
/// lookarounds, case folding, wide characters, empty arms and literals found by `memmem` in
/// short and long subjects.
#[test]
fn required_bytes_and_exact_filters_agree_with_the_interpreter() {
    let patterns = [
        r"(?:^|\n)[ \t>]*(?:\$\$|\\\[|\\begin\{)",
        r"\n[ \t]*(?:`{3,}|~{3,})[ \t]*\n?$",
        r"[\\`<\[!*_~\n]",
        r"\\\|",
        r"a(?=\$)",
        r"(?:ab)+c",
        r"x|",
        r"(?i)\x{212A}",
        r"(?i)caf\x{E9}",
        r"\x{20AC}",
        r"[^a]b",
        r"needle",
    ];
    let long = format!("{}needle{}", "-".repeat(70), "-".repeat(70));
    let subjects: [&[u8]; 11] = [
        b"text $$ x", b"\n> \\[", b"no math here", b"```\n~~~\n", b"a\\|b\\|", b"CAF\xc9 k", b"", b"a$",
        b"xxab", long.as_bytes(), b"needle needle",
    ];
    for pattern in patterns {
        for warm in [false, true] {
            let re = if warm { compile_with_dialect(pattern, Dialect::JavaScript) } else { cold_with_dialect(pattern, Dialect::JavaScript) };
            for subject in subjects {
                let input = Input::Latin1(subject);
                let end = subject.len();
                let mut spans = Vec::new();
                re.for_each_latin1_span(subject, false, |at, to| spans.push((at, to)));
                let mut want_spans = Vec::new();
                let mut at = 0;
                while let Some(m) = re.exec_interp(input, at, end, MatchOptions::default()) {
                    want_spans.push((m.start, m.end));
                    at = if m.end > m.start { m.end } else { m.end + 1 };
                    if at > end { break; }
                }
                assert_eq!(spans, want_spans, "{pattern} spans on {subject:?}, warm {warm}");
                for start in 0..=end {
                    let opts = MatchOptions::default();
                    let want = re.exec_interp(input, start, end, opts).map(|m| m.captures);
                    let what = format!("{pattern} on {subject:?} from {start}, warm {warm}");
                    assert_eq!(re.exec_latin1(subject, start, false).map(|m| m.captures), want, "{what}");
                    assert_eq!(re.exec(input, start, end, opts).map(|m| m.captures), want, "{what}");
                    assert_eq!(re.is_match_in(input, start, end, opts), want.is_some(), "{what}");
                    if re.lacks_required(input, start, end, false) {
                        assert!(want.is_none(), "{what}: a matching subject lacked a required byte");
                    }
                }
            }
        }
    }
}

/// A search that may begin anywhere rejects a subject of any width (UTF-16 units with and
/// without pair decoding, code points, a view over code points, UTF-8) holding none of the
/// characters one of which every match consumes, and agrees with the interpreter from every
/// start, cold and warm: line-ending and tab replacement patterns over text with astral
/// characters, folded atoms whose matches include wider characters (the Kelvin sign for
/// `k`), Latin-1 and wider literals, and classes reaching past 255.
#[test]
fn required_units_reject_wide_subjects_like_the_interpreter() {
    use regex::input::WideUnits;
    let patterns = [
        r"\r\n|\r", r"\t", r"(?i)k", r"[ \t]+#", r"caf\x{E9}", r"\x{20AC}x", r"[\x{E9}-\x{10F}]", r"a(?=b)b",
        r"(?:^|\n)[ \t>]*(?:\$\$|\\\[)", r"\d+px", r"\x1b7\x1b\[(\d+)A", r"\x1b_G|\x1bP|\x1b\]1337;",
    ];
    let subjects = [
        "\x1b[1m\u{2502}\x1b7\x1b[3A\u{1F600}", "\x1b7\x1b\u{1F600}[3A \x1b]1337", "\u{2502}\x1b7\x1b[", "x\u{1F600}y\r\nz", "\u{212A}elvin", "\u{8a9e}\tcol", "plain words", "caf\u{E9} \u{1F680}", "\u{20AC}x",
        "\u{1F600}\u{1F600}", "", "\u{17F}ab", "line\n> $$ \u{1F600}", "w 12px \u{1F600}", "\u{10F}",
    ];
    for pattern in patterns {
        for warm in [false, true] {
            let re = if warm { compile_with_dialect(pattern, Dialect::JavaScript) } else { cold_with_dialect(pattern, Dialect::JavaScript) };
            for subject in subjects {
                let units: Vec<u16> = subject.encode_utf16().collect();
                let points: Vec<u32> = subject.chars().map(u32::from).collect();
                let first = points.iter().position(|&point| point > 0xFFFF).unwrap_or(points.len());
                let view = WideUnits::new(&points, units.len(), first, false);
                let pairs = WideUnits::new(&points, units.len(), first, true);
                let inputs = [
                    (Input::Ucs2(&units), units.len()),
                    (Input::Utf16(&units), units.len()),
                    (Input::Wide(&view), units.len()),
                    (Input::Wide(&pairs), units.len()),
                    (Input::Ucs4(&points), points.len()),
                    (Input::Utf8(subject), subject.len()),
                ];
                for (kind, (input, end)) in inputs.into_iter().enumerate() {
                    for start in 0..=end {
                        if matches!(input, Input::Utf8(_)) && !subject.is_char_boundary(start) {
                            continue;
                        }
                        let opts = MatchOptions::default();
                        let want = re.exec_interp(input, start, end, opts).map(|m| m.captures);
                        let what = format!("{pattern} on {subject:?} as input {kind} from {start}, warm {warm}");
                        assert_eq!(re.exec(input, start, end, opts).map(|m| m.captures), want, "{what}");
                        assert_eq!(re.is_match_in(input, start, end, opts), want.is_some(), "{what}");
                        if re.lacks_required(input, start, end, false) {
                            assert!(want.is_none(), "{what}: a matching subject lacked a required character");
                        }
                    }
                }
            }
        }
    }
}

/// A search that may begin anywhere skips the units no match starts with and finds the
/// leftmost match a start-by-start anchored search finds, over every input width (one-byte,
/// UTF-16 with and without pairs, code points, views over code points with and without
/// pairs, UTF-8), from every start: classes and alternations of markup characters, a folded
/// alternation, a folded atom a wider character matches (the Kelvin sign), a word boundary
/// before the first unit, and a wide first character.
#[test]
fn portable_searches_skip_units_no_match_starts_with() {
    use regex::input::WideUnits;
    let patterns = [
        r"[\\`<\[!*_~\n]", r"(?i)https?://|ftp://|www\.", r"(?i)k", r"\x{E9}+", r"\bword", r"x|y",
        r"\x{1F600}", r"[^a]b", r"\$\$|\\\[", r"\x1b_G|\x1bP|\x1b\]1337;",
    ];
    let subjects = [
        "Prose with **bold**, a [link](https://example.com) and \u{1F680} emoji,\nwww.x.org",
        "\u{1F600}\u{212A}elvin kay", "caf\u{E9}\u{E9} ab ba", "a\u{1F600}b word", "$$ \\[ x", "", "xy",
        "\u{8a9e}\u{8a9e}\u{1F600} \u{1F600}www.", "plain words only",
    ];
    for pattern in patterns {
        let re = cold_with_dialect(pattern, Dialect::JavaScript);
        for subject in subjects {
            let units: Vec<u16> = subject.encode_utf16().collect();
            let points: Vec<u32> = subject.chars().map(u32::from).collect();
            let first = points.iter().position(|&point| point > 0xFFFF).unwrap_or(points.len());
            let view = WideUnits::new(&points, units.len(), first, false);
            let pairs = WideUnits::new(&points, units.len(), first, true);
            let latin1: Option<Vec<u8>> = points.iter().map(|&p| u8::try_from(p).ok()).collect();
            let mut inputs = vec![
                (Input::Ucs2(&units), units.len()),
                (Input::Utf16(&units), units.len()),
                (Input::Wide(&view), units.len()),
                (Input::Wide(&pairs), units.len()),
                (Input::Ucs4(&points), points.len()),
                (Input::Utf8(subject), subject.len()),
            ];
            if let Some(bytes) = &latin1 {
                inputs.push((Input::Latin1(bytes), bytes.len()));
            }
            for (kind, (input, end)) in inputs.into_iter().enumerate() {
                let boundary = |at: usize| !matches!(input, Input::Utf8(_)) || subject.is_char_boundary(at);
                for start in (0..=end).filter(|&at| boundary(at)) {
                    let anchored = MatchOptions { anchored: true, ..MatchOptions::default() };
                    let mut want = None;
                    let mut at = start;
                    while at <= end {
                        if let Some(m) = re.exec_interp(input, at, end, anchored) {
                            want = Some(m.captures);
                            break;
                        }
                        if at == end {
                            break;
                        }
                        at = input.advance_one(at, end);
                    }
                    let what = format!("{pattern} on {subject:?} as input {kind} from {start}");
                    let opts = MatchOptions::default();
                    assert_eq!(re.exec_interp(input, start, end, opts).map(|m| m.captures), want, "{what}");
                    let budget = MatchOptions { budget: Some(64), ..opts };
                    if let ExecStop::Matched(m) = re.exec_with_budget(input, start, end, budget) {
                        assert_eq!(Some(m.captures), want, "{what}, budgeted");
                    }
                }
            }
        }
    }
}

/// Warm searches over fixed-width UTF-16 units and code points whose patterns few units can
/// start run the native matcher at each candidate start, and agree with the interpreter from
/// every start: folded alternations, markup classes, captures, a lookbehind before the first
/// unit, a heavily backtracking pattern that exhausts the shared budget, and wide subjects
/// whose candidates are sparse or absent.
#[test]
fn sparse_wide_starts_agree_with_the_interpreter() {
    let patterns = [
        r"(?i)https?://|ftp://|www\.", r"[\\`<\[!*_~\n]", r"(?<=a)(b)c", r"(x+x+)+y$", r"(?i)k(e)", r"\[([^\]]*)\]",
        r"\x{E9}t\x{E9}", r"\x1b_G|\x1bP|\x1b\]1337;|\x1b\]66;", r"\x1b7\x1b\[(\d+)A",
    ];
    let subjects = [
        "\x1b[38;5;245m\u{2502}\x1b[0m text \x1b[1mb\x1b[22m \u{1F600}\x1b]66;x \x1b7\x1b[12A\x1b_G".to_string(),
        format!("{}\x1b7\x1b[\x1bP", "\u{2502}\x1b[0m".repeat(20)),
        "Prose with **bold**, a [link](https://example.com) and \u{1F680} emoji,\nwww.x.org FTP://h".to_string(),
        "\u{212A}elvin KEY ke abc ab bc".to_string(),
        format!("{}y", "x".repeat(40)),
        format!("{}yz", "x".repeat(40)),
        format!("{}https://example.com", "h".repeat(40)),
        "\u{8a9e}\u{E9}t\u{E9} [a\u{1F600}] www.".to_string(),
        String::new(),
    ];
    for pattern in patterns {
        let re = compile_with_dialect(pattern, Dialect::JavaScript);
        for subject in &subjects {
            let units: Vec<u16> = subject.encode_utf16().collect();
            let points: Vec<u32> = subject.chars().map(u32::from).collect();
            for (kind, (input, end)) in [(Input::Ucs2(&units), units.len()), (Input::Ucs4(&points), points.len())].into_iter().enumerate() {
                for start in 0..=end {
                    let opts = MatchOptions::default();
                    let want = re.exec_interp(input, start, end, opts).map(|m| m.captures);
                    let what = format!("{pattern} on {subject:?} as input {kind} from {start}");
                    assert_eq!(re.exec(input, start, end, opts).map(|m| m.captures), want, "{what}");
                    assert_eq!(re.is_match_in(input, start, end, opts), want.is_some(), "{what}");
                }
            }
        }
    }
}

/// A view's point and offset maps invert each other at every point boundary, and an offset
/// between a pair's halves names no point, from either side of the cursor.
#[test]
fn wide_view_points_and_offsets_invert() {
    use regex::input::WideUnits;
    for subject in ["ab\u{1F600}cd\u{1F680}\u{1F680}e", "\u{1F600}", "x\u{1F600}yz", "plain"] {
        let units: Vec<u16> = subject.encode_utf16().collect();
        let points: Vec<u32> = subject.chars().map(u32::from).collect();
        let first = points.iter().position(|&point| point > 0xFFFF).unwrap_or(points.len());
        let view = WideUnits::new(&points, units.len(), first, false);
        let mut offsets = vec![0];
        for &point in &points {
            offsets.push(offsets.last().copied().unwrap_or(0) + if point > 0xFFFF { 2 } else { 1 });
        }
        for order in [false, true] {
            let mut indices: Vec<usize> = (0..offsets.len()).collect();
            if order {
                indices.reverse();
            }
            for point in indices {
                assert_eq!(view.offset_of(point), offsets[point], "{subject:?} point {point}");
                assert_eq!(view.point_of(offsets[point]), Some(point), "{subject:?} offset {}", offsets[point]);
            }
        }
        for offset in 0..=units.len() + 1 {
            if !offsets.contains(&offset) {
                assert_eq!(view.point_of(offset), None, "{subject:?} offset {offset}");
            }
        }
    }
}
