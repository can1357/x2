# 0002 — Canonical front-end dumps instead of `ast.dump()` text

## Context

PLAN.md §2.8 asks for the AST to be dumpable "in exactly `ast.dump()` format" so the parser can be compared with CPython. Reproducing that text in Rust requires Python's shortest-float `repr` and Unicode printability tables inside the front end, which exist only to serve the test.

## Decision

The T0 comparison uses a canonical text defined in `docs/contracts/frontend.md` §6 and produced on the CPython side by `corpus/oracles/dump.py` from the `tokenize`, `ast` and `symtable` modules. It carries every field of every node in grammar order and the exact value of every constant (float bit patterns, big ints, bytes, strings as ASCII-escaped JSON). The Rust writers in `crates/frontend/src/dump.rs` emit the same text.

## Evidence

`dump.py` ran for all four kinds over 1,419 files (CPython 3.14.6's `Lib/` and `corpus/t0`) with byte-identical output across two runs. In those files every AST position is an exact byte offset of the decoded source, so one span per node loses nothing.
