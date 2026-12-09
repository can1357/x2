# 0016 — Use xutf for text scanning

## Context

External crates outside x2's pre-approved list (a bigint crate, `unicode-ident`, `unicode-normalization`, `libc`, `memchr` and a shortest-round-trip float-digit crate) require an ADR. The interpreter scans source text and Python strings and bytes for line boundaries, delimiters, substrings and source coordinates. Python strings use canonical PEP 393-style Latin-1, UCS-2 or UCS-4 code-point storage, including lone surrogates; these are not UTF-8 or UTF-16 strings.

## Decision

Add xutf 2.3 as a workspace dependency for allocation-free text scanning where its semantics match Python and the storage representation. Use UTF-8 decoding operations only on actual UTF-8. For Python string storage, use only code-unit operations appropriate to the storage width, with ASCII-only line ends or needles on Latin-1. In particular, UTF-8 Unicode line splitting cannot recognize the Latin-1 single-byte NEL; retain a correct fallback for that case. Preserve existing Python-visible semantics, including lone surrogates and newline handling. Keep existing scalar and memchr paths where xutf does not match semantics or has no measured advantage.

## Evidence

On Apple M4, xutf's line scanner was measured 2–3× faster than memchr iteration on real text and 10× faster than character loops; its UTF-16 unit substring search was measured 20–35× faster than naive search. Its byte-set count was measured 6× faster than scalar counting. Tiny one-shot scans and up to three-byte single searches are not consistently faster, so those remain with existing approaches. These figures are library benchmarks, not measurements of x2.
