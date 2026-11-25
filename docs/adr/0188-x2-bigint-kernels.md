# 0188 — x2-owned kernels for large-integer products, division and decimal conversion

## Context

ADR 0112 approved `num-bigint` (with `num-integer`) as the arbitrary-precision backend for
integers wider than the sixteen inline limbs. Python `int` and JavaScript BigInt share it
through `objects::numeric`.

num-bigint 0.5.1 multiplies with schoolbook up to 32 limbs, Karatsuba up to 256, and above that
Toom-3 with heap temporaries. It has no transform. Its division is Burnikel–Ziegler above 64
divisor limbs, built on that multiplication. Its decimal output splits the number with that
division, and its decimal parser is quadratic.

At 5k–16k limbs, x2 multiplied 2.4–3× slower than node and divided 1.6× slower. Node uses
scratch-buffer Toom-3 and an FFT. `bench/micro/bigint_floordiv_huge` (a 10k-by-5k-limb
quotient) ran at ×0.66 of node in both languages. Commit 61cea491 added a single-prime
(Goldilocks) transform for products of at least 8192 limbs.

## Decision

Wide integers stay `num-bigint` values, and so do small and linear operations: addition,
shifts, scalar products, and products where an operand is under 32 limbs. The following
operations convert the magnitudes to little-endian `u64` limb slices at the boundary and run
x2 kernels in `objects::int`:

- products of two operands of at least 32 limbs;
- squares and powers;
- division and remainder with a divisor of at least 64 limbs;
- the decimal text of every heap integer;
- decimal parsing from 1216 digits.

The kernels are:

- **Multiplication** (`int::product`). One dispatcher on the shorter operand's length:
  - schoolbook below 32 limbs;
  - subtractive Karatsuba, then Toom-3 (points 0, 1, −1, 2, ∞ with Bodrato's interpolation)
    from 160 limbs. Both recurse inside one workspace of `5n + 64` limbs allocated per
    top-level product. There is no allocation in the recursion;
  - products at most half as long as the other operand, multiplied as slices of the longer;
  - a number-theoretic transform from 1200 limbs on aarch64 and 4800 on x86-64, whose
    slower 64×64-bit multiplier keeps Toom-3 ahead up to there (`kernel_thresholds` on the
    x86-64 build box, 2026-11).

  Squaring has its own thresholds: Karatsuba from 32 limbs, Toom-3 from 200, the transform
  from 1200 (aarch64) or 3000 (x86-64).
- **Transforms.** `int::ntt` is a three-prime transform: the primes are `c·3·2^k + 1` between
  2^61 and 2^62, and each 64-bit limb is one coefficient. It uses Montgomery arithmetic with
  lazy reduction, `2^k` and `3·2^k` lengths (a radix-3 layer ahead of the radix-2 layers), and
  Garner reconstruction with carry propagation. The Goldilocks transform from 61cea491 (four
  16-bit coefficients per limb, `2^k` lengths) remains selectable through
  `product::TRANSFORM_KERNEL`. The two are measured against each other at 1k–64k limbs; the
  one that loses at every size is removed. If each wins a range, the dispatcher keeps both,
  with the measured crossover recorded here.
- **Division** (`int::division`). Knuth's algorithm D uses a Möller–Granlund reciprocal for
  the quotient digit estimates. It handles divisors under 64 limbs and quotients under 64
  limbs. When the quotient is much shorter than the divisor (`2·(len + 2) < n`), it is
  estimated from the leading `2·len + 1` and `len + 2` limbs, which puts it within one of the
  true quotient, and then corrected against one product. Otherwise the division is
  Burnikel–Ziegler (D2n1n/D3n2n) over the dispatcher's multiplication, with V8's block sizing:
  the divisor is padded to `j·2^k` limbs with `j ≤ 64`, so the halving recursion ends in
  schoolbook blocks of `j` limbs. When the dividend's top block holds at most `n/2`
  significant limbs (a quotient barely longer than a block), those limbs and the next block
  divide directly instead of by a full D2n1n. `divmod` produces both results in one division. Quotient-only
  callers do not export a remainder; opposite-sign Python floor division rounds up the
  magnitude only when the division is inexact. In the last D3n2n block, the estimated quotient
  `q` is corrected by comparing its product with the low divisor block against the residual
  dividend. Bounds from one leading limb of each factor usually settle that comparison;
  overlapping bounds use the full product, including to distinguish exact multiples.
- **Decimal conversion** (`int::decimal`). Divide and conquer over the powers `10^(19·2^i)`.
  To text: balanced divisions down to 32-limb blocks, then repeated division by `10^19` with
  a reciprocal. From text: balanced products of the two halves of the digit string.

Python's flooring and JavaScript's truncating semantics stay in `numeric.rs`. They are applied
to the unsigned quotient and remainder that the kernels return.

## Evidence

Baseline, CPU milliseconds, best of 5–9 runs. Columns are multiply `n×n`, square of `n`
limbs, and a `2n/n` quotient (`/tmp/perf-bigint-kernel/scaling.{js,py}`, built before
61cea491):

| limbs | node mul | x2 mul | node square | x2 square | node div | x2 div (js / py) |
|---|---|---|---|---|---|---|
| 1000 | 0.140 | 0.191 | 0.140 | 0.122 | 0.349 | 0.452 / 0.457 |
| 5000 | 0.920 | 2.221 | 0.720 | 1.676 | 3.731 | 5.887 / 5.897 |
| 8000 | 1.697 | 4.292 | 1.471 | 3.354 | 6.714 | 10.974 / 11.032 |
| 16000 | 4.014 | 12.145 | 3.313 | 11.429 | 21.495 | 35.169 / 45.892 |

The decimal text of 5000 limbs took 5.9 ms in x2 and 6.7 ms in node; parsing it took
6.8 ms in x2. CPython 3.15 took 9.0 ms to multiply at 5000 limbs and 18.4 ms to divide.

Correctness: randomized differential tests against num-bigint run every kernel across each
threshold. They use deterministic seeds and cover random, all-ones, power-of-two, sparse and
mixed limb patterns, unbalanced operands, the maximal transform coefficients, near-multiple
dividends, and saturated D3n2n quotient blocks. Both language semantics are checked
end-to-end (`crates/objects/tests/numbers_wide.rs`). The ignored `kernel_scaling` and
`kernel_thresholds` tests time the kernels against num-bigint and against each other.
