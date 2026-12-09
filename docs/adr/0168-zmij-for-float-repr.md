# 0168 — `zmij` replaces `ryu` for the shortest float representation

## Context

`objects::float::with_repr` produces `repr(float)`: the shortest decimal string that reads
back as the same binary64, in CPython's notation. Every `repr`/`str` of a float, `%r`, `{!r}`,
f-strings without a format spec, `json.dumps`, `pickle` protocol 0 and `float.__format__('')`
go through it. It used `ryu` (a pre-approved crate, needing no ADR) for the digits and rewrote ryu's
notation where CPython's differs.

In `json.dumps` of float-heavy data the conversion is the largest single cost: 30 % of the
encoder's samples on the x86-64 build box for the json-serde document (`ryu::d2s::d2d` 12.3 %,
`write_mantissa_long` 6.5 %, `format64` 5.6 %, `with_repr` 5.5 %).

Since Ryu (2018), Schubfach (Giulietti, 2020) and its refinements produce the same shortest
digits with one or two 128-bit multiplications and no digit-removal loop. `zmij` is David
Tolnay's Rust port (the author of the `ryu` crate x2 used) of Victor Zverovich's C++
implementation of Schubfach with yy-style digit output.

## Decision

- The workspace depends on `zmij = "1.0"` (1.0.23 in `Cargo.lock`; MIT licence; `no_std`, no
  dependencies, a build script that only reads the compiler version) instead of `ryu`, which
  had no other user and is removed.
- `with_repr` calls `zmij::Buffer::format_finite` and keeps the notation rules it had: zmij
  writes positional notation for decimal exponents −5 to 15, which contains the range
  `1e-4 <= |x| < 1e16` where `repr` is positional, with the `.0` of whole numbers and `-0.0`;
  outside it `adjust_repr` rewrites the digits to CPython's `d.ddde±XX` (it parses zmij's
  `e+16` as it parsed ryu's `e16`). Non-finite values never reach zmij.

## Evidence

- Shortest round-trip digits are unique up to the choice among equally short candidates, where
  CPython (David Gay's `dtoa`, mode 0), ryu and zmij all take the one closest to the exact
  value. zmij's own test-suite compares it with ryu on 10⁸ random doubles.
- x2's check, `crates/objects/tests/float_repr.rs`: `repr` of 2.2 million doubles (every
  power of ten and of two in range with its neighbours, the subnormal and overflow boundaries,
  the 1e-5/1e-4/1e16/1e17 notation boundaries from both sides, integers up to 2⁵³, 17-digit
  decimals, and a fixed pseudo-random sequence of bit patterns) is hashed and compared with
  the digest CPython 3.15.2 gives for the same sequence; a few hundred spot values are
  compared as text.
- Speed: see the step report (box) for `json.dumps` and for `repr(float)` alone.

## Consequences

- `repr(float)` and everything built on it is faster; no output changes.
- A second double-to-string algorithm is not kept: the `%`/`format` conversions with a
  precision (`'%.3f'`, `format(x, '.17g')`) use their own correctly rounded path and are
  unaffected.

## Alternatives rejected

- **Keep ryu.** Correct, but 1.5–2 times slower per conversion.
- **A hand-written Schubfach in `objects`.** About 600 lines plus a 617-entry table of powers
  of ten to write, review and fuzz, for no gain over a maintained crate with the same licence
  terms x2 already accepted for ryu.
- **`dragonbox`/`dragonbox_ecma`.** Comparable speed; zmij is the faster of the two in its
  author's benchmark and has ryu's exact notation, so `adjust_repr` is unchanged.
