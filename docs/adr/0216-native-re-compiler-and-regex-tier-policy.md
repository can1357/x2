# 0216 — `re` compiles patterns in Rust; regular expressions tier up by work done

## Context

`re.compile` ran CPython's `re._parser` and `re._compiler` in Python and handed a code list
to `_sre`: 151 µs per pattern cold (CPython 27 µs); the 32 patterns the http-server program
compiles at import took 2.0 ms. And the first matches of a pattern paid for its fastest tier:
`_sre` translated the SRE words to `crates/regex` on the second match, or on the first over 64
units or more, and `crates/regex` compiled native code on its first search. A simple pattern's
second match cost 20.6 µs, a first JavaScript `exec` 38 µs, and the first `textwrap.wrap`
8.3 ms, most of it building the Unicode sets of `\w`, `\d`, `\s` by testing all 1,114,112 code
points (`case_changes` did the same for case-insensitive sets).

## Decision

**Compiler.** `crates/builtins/src/stdlib/sre/source.rs` is `re._parser.parse` and
`re._compiler._code` of CPython 3.15.2 in Rust, step for step over the same intermediate form
(`SubPattern` and its `(op, av)` items, the branch prefix and set folding, `_optimize_charset`
with its 256- and 65,536-entry maps and `IndexError` retries, the `INFO` block, widths with
Python's unbounded sums). It produces the SRE words, flags, group count and `groupindex`
`re._compiler.compile` would, or declines (`None`) wherever the Python code raises or warns
(every `PatternError`, the `OverflowError`/`ValueError` cases, every `FutureWarning`), for
`re.DEBUG`, `\N{...}`, group names that are not ASCII identifiers and nesting deeper than 50
groups, so those still get the parser's own errors, warnings and recursion behaviour.

**Leaf.** It is reached through the leaf accelerator `_x2_re.compile_source(pattern, flags)`
(`docs/contracts/builtins.md`, "Leaf accelerators"), which accepts only an exact `str` or
`bytes` pattern and exact `int` flags in the C `int` range, and builds the `re.Pattern` as
`_sre.compile` does (`Pattern.pattern`, `flags` with the inline flags and the implied
`re.UNICODE`, `groups`, `groupindex`, `indexgroup`, pickling by `(pattern, flags)`).
`lib/re/__init__.py` executes the pinned standard library's `re/__init__.py` in the importer's
module, keeping CPython's file, `__file__`, `__path__` (so `re._parser`, `re._compiler`,
`re._constants`, `re._casefix` are CPython's, unchanged) and every function but `_compile`,
which it redefines with one change: on a cache miss, while `re._compiler.compile` is the
standard one, it asks the leaf first and runs `_compiler.compile` when the leaf declines.
`re._cache`/`re._cache2` keep their sizes and order. Without the leaf (`-X x2_leaves=off`)
`_compile` is CPython's. When the roadmap's unit 3.3 ports `re`, the leaf folds into it.

**Tier policy** (`crates/regex/src/tier.rs`). A pattern's first matches run in its portable
tier, which needs no preparation: the SRE words for `_sre`, `crates/regex`'s interpreter for
the Rust API and regular JavaScript patterns, the JavaScript backtracker for the others. Each
portable match charges its work (SRE or interpreter steps; units scanned for the JavaScript
backtracker) to the pattern's `Warmup`. The compiled tier (for `_sre` the translation to
`crates/regex`, then the lazy DFA and native JIT) is prepared once the work reaches
`WARM_WORK` (8,192 steps, about what preparing costs, so the total stays within twice the best
choice made in hindsight), or before an unanchored search spanning `LONG_SEARCH` (8,192) units.
Python's Unicode classes (`\d`, `\s`, `\w` and `_sre`'s line breaks) are static range
tables generated from the pinned CPython (`crates/regex/src/classes.rs`, `classes.py`;
a test checks them against the `unicode` crate's predicates), so the first Unicode class a
process prepares costs a copy, not a pass over the property records (0.4 ms); other
property sets are built from the records' runs (`charset::record_property_set`) and the
case-change tables from the code points the case tables list
(`unicode::{lower,upper,casefold}_mapped`).

## Consequences

- 23 cold compiles take the leaf's time plus `_compile`'s; patterns compiled at import stop
  costing their Python compile. A differential test compiles every pattern literal of the
  standard library and a corpus of corner cases with several flag sets both ways and requires
  identical programs, flags, groups and `groupindex`, or a decline exactly where Python raises
  or warns.
- A pattern used a few times on short subjects never builds native code; one used on long
  subjects compiles at once; a hot pattern switches after a bounded amount of slower work.
  Tests that exercise the JIT tiers mark their patterns warm.
- `dir(re)` also lists `_compile_source` and `_standard_compile`; a program that replaces
  `re._parser.parse` (not `re._compiler.compile`) no longer sees it called for `re.compile`.
