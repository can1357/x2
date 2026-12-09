# 0017 — Quickened forms outside the `0xd0–0xdd` range

## Context

The bytecode design reserves `0xd0–0xdd` for the quickened forms, and the abi opcode table
filled it exactly: `LOAD_ATTR_SLOT` … `GET_ITEM_DICT`, 14 forms. Designing the inline caches
(`docs/contracts/caches.md`) showed three more forms carry most of the attribute traffic of the
benchmark suite:
- `STORE_ATTR_DICT`: `self.x = v` on instances with split-key inline values;
- `LOAD_ATTR_MODULE`: `math.sqrt`, guarded by the module namespace's keys version;
- `LOAD_ATTR_CLASS`: class constants and `Cls.attr`, guarded by the type version.

Only `0xde` and `0xdf` remain free after `0xdd`. The next free bytes below are `0xbd–0xcf`,
between the arithmetic families and the quickened block. `0xe0–0xef` is reserved for the JIT
and `0xf0–0xff` for instrumentation.

## Decision

`0xde STORE_ATTR_DICT` and `0xdf LOAD_ATTR_MODULE` complete the `0xd0–0xdf` block, and
`0xcf LOAD_ATTR_CLASS` takes the top byte of the free `0xbd–0xcf` range. The quickened set is
whatever the opcode table declares with a canonical opcode (`Op::canonical() != self`), never a
byte range. Code that needs "is this byte quickened" asks the table (the vm's `is_quickened`)
rather than testing `0xd0..=0xdd`. The abi tests check the families, not the range.

## Evidence

The free-byte census is in `crates/abi/src/opcodes.rs` (`reserved_ranges_are_empty`). The
attribute benchmarks (attr_access 5.1×, deltablue 4.1×, raytrace 2.6× slower than the oracle
before quickening) are dominated by instance stores, module attribute loads and class constants.

## Consequences

- One quickened form sits outside the contiguous block. Tables and tests derived from
  `Op::canonical()` are unaffected.
- Further forms take bytes from `0xbd–0xce` downwards, recorded in the opcode table. The
  quickening rule is unchanged: only the core word's opcode byte changes, within a family.
- JIT: the recorder recognises quickened forms through `Op::canonical()`, so their
  bytes do not matter.

## Alternatives rejected

- Renumbering the block to keep the forms contiguous: churn in the abi table and every
  disassembler test, for no runtime benefit.
- Taking a JIT or instrumentation byte: those ranges are reserved (`docs/contracts/jit-room.md`).
- Doing without the forms: the three cases would stay on the generic path, against the
  90 % hit-rate target for attribute, global and call sites.
