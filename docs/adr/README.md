# Architecture decision records

The orchestrator writes an ADR before a frozen contract change lands. PLAN.md §2 deviations require an ADR; PLAN.md also requires ADRs for external crates outside its approved list and for the default-driver decision at Gate 5.

## Numbering and format

Use `docs/adr/NNNN-title.md`, with a four-digit sequential number starting at `0001` and a descriptive hyphenated title.

```markdown
# NNNN — Title

## Context

The problem, constraints and relevant existing contract.

## Decision

The chosen change.

## Evidence

The oracle observations, measurements or other evidence supporting it.
```

## Index

| Number | Decision | Record |
|---|---|---|
| 0001 | Register-spill assembly for the conservative stack scan | [0001](0001-register-spill-asm-for-conservative-scan.md) |
| 0002 | Canonical front-end dumps instead of `ast.dump()` text | [0002](0002-canonical-front-end-dumps.md) |
| 0003 | Handler bodies take their operands as a parameter (`WIDE` reuses them) | [0003](0003-handler-bodies-take-operands.md) |
| 0004 | Native functions use the objects crate's `NativeFn` signature | [0004](0004-native-function-signature.md) |
| 0005 | Frame top is `BASE + max(framesize, nargs)`; 16-byte exception entries | [0005](0005-frame-top-and-exception-entries.md) |
| 0006 | `Thread.depth` counts Python frames at every frame push | [0006](0006-recursion-depth-counts-python-frames.md) |
| 0007 | Suspended generators are not closed at exit before Phase 7 | [0007](0007-generators-not-finalized-at-exit.md) |
| 0008 | Native standard-library modules are lazily initialised Rust modules | [0008](0008-native-stdlib-modules-in-builtins.md) |
| 0009 | Weak references on a tracing collector | [0009](0009-weak-references-and-deferred-finalisation.md) |
| 0010 | One generic family for Rust-owned native objects | [0010](0010-generic-native-object-family.md) |
| 0011 | Code objects expose no CPython bytecode | [0011](0011-no-cpython-bytecode-on-code-objects.md) |
| 0012 | Scope of the `sys` module | [0012](0012-sys-module-scope.md) |
| 0013 | The `gc` module on a non-generational tracing collector | [0013](0013-gc-module-on-a-tracing-collector.md) |
| 0014 | The import system and the standard library | [0014](0014-import-system.md) |
| 0015 | No `parking_lot` rule for mutexes | [0015](0015-mutex-lint-removed.md) |
| 0016 | Use xutf for text scanning | [0016](0016-xutf-scanners.md) |
| 0017 | Quickened forms outside the `0xd0–0xdd` range | [0017](0017-quickened-opcode-range.md) |
| 0018 | Polymorphic attribute load sites | [0018](0018-polymorphic-attribute-sites.md) |
| 0019 | The threaded driver is the default | [0019](0019-default-driver-threaded.md) |
