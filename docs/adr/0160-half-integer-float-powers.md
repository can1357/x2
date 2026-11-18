# 0160 — Half-integer float powers are correctly rounded, not the C library's

## Context

CPython's `float.__pow__` returns the platform C library's `pow(x, y)` for every finite pair
with a positive base. No C library rounds `pow` correctly (glibc documents up to 0.52 units in
the last place), and two libraries disagree on about one result in a thousand, so CPython itself
prints different last digits on Linux and macOS. The call is also slow: glibc's `pow` takes 15 ns
(47 cycles in a trace) on the benchmark machine, 75 ms of a 500 000-step `nbody` run whose loop
computes `d2 ** -1.5` ten times a step, against 3.5 ns for the square root and division the same
power is made of.

A power with a half-integer exponent is `sqrt(x) ** n` for an odd `n`: one square root, a few
multiplications and at most one division.

## Decision

`x ** c` with `c` a half-integer of magnitude at most 8.5 (`c = n / 2`, `n` odd, `|n| <= 17`)
and a base in `[2^-e, 2^e]`, `e = min(900, 1800 / |n|)`, is the binary64 number nearest the
exact value (ties cannot occur unless the result is exact). `objects::halfpow` computes it:

- A fast path of correctly rounded IEEE-754 operations (`sqrt`, `+ - * /`, and the exact
  rounding error of a product, `fma(a, b, -(a * b))`) that carries the power as a rounded high
  part and a remainder, with an error below 2^-100 of the result, and ends in a rounding test:
  the result is rounded with the remainder scaled by `1 + 2^-40` and by `1 - 2^-40`, and taken
  when both agree.
- Integer arithmetic (`num-bigint`: the integer square root of the power scaled to 121 bits)
  when they differ: bases within a few units in the last place of a power of two, and about one
  random base in 2^39.

The fast path is written once over a trait of those operations, so the interpreter and a trace
recorder perform the same operations in the same order. Every tier and every entry computes the
same value: `**` and `**=` (the interpreter's float fast path and `float.__pow__`), `pow()`,
`int ** float`, a run-time exponent that happens to be a half-integer, `math.pow` (CPython
keeps `math.pow(x, y) == x ** y`; so does x2), the baseline tier (which calls the
interpreter's operation) and traces (`helpers::POW`, which is `float::positive_power`; a
constant half-integer exponent guards the base range instead of `x > 0` and needs no overflow
guard). `x ** 0.5` is `math.sqrt(x)`.

A trace computes a constant half-integer power of at most `±3.5` without the call: the
recorder runs the same fast path over the trait with an implementation that emits IR (the
product error is the `MULERR` instruction, a fused multiply) and guards that the two
candidates agree; where they do not, the exit lets the interpreter take the exact path. On an
x86-64 CPU without FMA3 the trace keeps the call.

Everything else is unchanged and CPython's: zero, negative, infinite and NaN operands,
`ZeroDivisionError`, the complex result of a negative base, `OverflowError`, bases outside the
range above (where a power may overflow, underflow or have a subnormal remainder: the C library
decides, as before), and every exponent that is not such a half-integer.

## Consequences

- x2's result differs from CPython's on the same machine by one unit in the last place where
  the C library's `pow` misrounds: 0.084 % of random bases for `x ** -1.5` against glibc 2.43
  and 0.13 % against Apple's libm; never by more. The results are the same on every platform.
- Measured on the Linux box (Xeon w9-3495X, glibc 2.43): the interpreter's `x ** -1.5` costs
  13.1 ns over a multiplication instead of 17.8, `x ** 0.5` 9.4 instead of 17.4; `nbody/1.py`
  (500 000 steps, `--jit=on`) 198 ms instead of 219 with the power still a helper call from the
  trace (1 032 cycles a step instead of 1 221). A trace can emit the fast path's operations
  inline, which the helper call does not yet do.
- The power is defined by x2, not by the C library: `ctypes` or C-extension calls of `pow` may
  return a neighbouring double for the same operands.
- `math.pow` follows; `cmath`, `decimal`, `complex.__pow__` and integer-exponent float powers
  do not change.
