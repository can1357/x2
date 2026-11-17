# 0040 — Unicode 17.0.0: grapheme, block and XID tables; identifiers from the `unicode` crate

## Context

CPython 3.15.2 moves to Unicode 17.0.0 and adds `unicodedata.block`,
`grapheme_cluster_break`, `indic_conjunct_break`, `extended_pictographic`, `isxidstart`,
`isxidcontinue` and `iter_graphemes` (UAX #29 extended grapheme clusters, returning
`Segment` objects). The lexer used the `unicode-ident` crate and `str.isidentifier` used
categories plus the `unicode-normalization` crate; the pinned versions of both are
Unicode 18.0.0, so identifiers would disagree with the oracle for characters added in 18.

## Decision

- `crates/unicode/generate.py` (run with CPython 3.15.2, hash-pinned UCD 17.0.0 zip) takes
  every answer from the oracle and cross-checks it against the UCD files.
- Grapheme-cluster break, conjunct break, `Extended_Pictographic`, `XID_Start` and
  `XID_Continue` share one two-stage trie of u16 values (91,136 bytes); blocks are 346
  sorted ranges searched by binary search (a trie column would cost 178 KB).
- `unicode::grapheme::next_boundary` implements GB3–GB999 with GB9c and GB11 as a forward
  state machine over a code-point accessor, with no context outside the segmented range
  (as CPython does for `start`).
- `unicode::is_xid_start`/`is_xid_continue` are the single source for identifiers: the
  lexer and `str.isidentifier` should use them (and identifier NFKC should use
  `unicode::normalization`), so identifier semantics follow the oracle's database version
  rather than whatever version the external crates are pinned to.

## Consequences

Generated tables grow from 1,427,171 to 1,549,275 bytes. `crates/unicode/tools/verify.py`
compares every database-dependent answer (81 properties over all 0x110000 code points plus
50,000 grapheme sequences) of an interpreter with digests blessed from the oracle.
