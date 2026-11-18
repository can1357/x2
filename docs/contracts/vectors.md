# Object-runtime oracle vectors (v1)

Authority: PLAN §2.2 V3–V5, §2.4 and §3.1. Expectations are CPython
**3.14.6**, on the pinned 64-bit oracle, not hand-authored Python approximations.
No interpreter, Python source parser, or Rust build is needed to generate them.

## Generation and reproducibility

Run each `corpus/vectors/gen_*.py` with the oracle and **no arguments**. Each writes
only JSON Lines to stdout, with one case per line and a final newline. Errors
being tested are records, not generator failures. A generator failure exits
nonzero. The scripts use only the standard library; no network, clock, locale
changes, salted hashes, unordered iteration, or environment-dependent inputs.
`n` formatting uses the process's initial C numeric locale. Each random generator
owns a `random.Random` with the fixed seed listed below.

`cargo x vectors` stores a script's stdout at
`corpus/vectors/out/<area>.jsonl`, dropping `gen_` and `.py` from its name.
Generators themselves never create or modify `out/`. Files beginning with `_`
are shared implementation modules, not generators. For a direct invocation:

```sh
PYTHONDONTWRITEBYTECODE=1 /Users/can/.local/share/uv/python/cpython-3.14.6-macos-aarch64-none/bin/python3.14 corpus/vectors/gen_int_arithmetic.py
```

Expectations hold for the machine that generated them: CPython's float operations use the CPU
and the C library, which differ between platforms in two ways the vectors record. A NaN made from
non-NaN operands (`inf - inf`, `0 * inf`, `divmod(inf, x)`) is the CPU's default NaN,
`7ff8000000000000` on arm64 and `fff8000000000000` on x86-64; `**` calls the C library's `pow`,
whose last-bit rounding differs (`9007199254740991 ** -1` is `3ca0000000000000` with macOS's
libm, the correctly rounded `3ca0000000000001` with glibc). x2 does what the local CPython does,
so run `cargo x vectors` on the machine that runs the vector test; `out/` is not committed.

The stable interface is the schema and operation table, not line positions.
There are deliberately repeated cases: random sampling and boundary grids
intersect. Keep their order when comparing regenerated outputs.

## JSONL schema

Every line is a JSON object with exactly these three keys:

```json
{"op":"add","args":[{"t":"int","v":"70368744177663"},{"t":"int","v":"1"}],"out":{"value":{"t":"int","v":"70368744177664"},"repr":"70368744177664"}}
```

- `op`: one operation name from the closed tables below.
- `args`: an ordered JSON array of typed values. Arity is specified below.
- `out`: exactly one of these two shapes:
  - Success: `{"value": <typed value>, "repr": <JSON string>}`.
  - Failure: `{"exception": <JSON string naming the builtin exception class>}`.

Failure records carry the exact exception **class name**, not a message,
traceback, or value. Success `repr` is exactly CPython's `repr(result)`, not a
serialization used to reconstruct the result. For example, an operation `repr`
on float `1.0` returns a typed string `"1.0"`, and its success `repr` is the JSON
string `"'1.0'"`. Repr text and typed data are two independent checks.

### Typed values

There are no JSON numeric literals anywhere in a record. Decode by `t`, using
only the indicated fields; every listed shape is exact, with no extra fields.

| `t` | Fields besides `t` | Meaning |
|---|---|---|
| `none` | none | Python `None` |
| `bool` | `v`: JSON boolean | Exact Python bool, distinct from int |
| `int` | `v`: decimal JSON string | Arbitrary-precision exact integer; `0` or optional `-` followed by nonzero digit and remaining digits; no `+`, leading zeroes, or `-0` |
| `float` | `v`: JSON string of 16 lowercase hexadecimal digits | IEEE-754 binary64 bits, most-significant nibble first, no `0x`; no decimal companion field |
| `str` | `v`: JSON string | Unicode code-point sequence, with no lone surrogate code points |
| `bytes` | `v`: even-length lowercase hexadecimal JSON string | Raw bytes, two digits per byte; empty bytes are `""` |
| `tuple` | `v`: JSON array of typed values | Exact tuple, recursively encoded |
| `list` | `v`: JSON array of typed values | Exact list, recursively encoded |
| `complex` | `real`, `imag`: typed `float` values | Exact complex number; necessary because negative-base fractional `**` can succeed with a complex result |

For example, `-0.0` is `{"t":"float","v":"8000000000000000"}`;
positive infinity is `{"t":"float","v":"7ff0000000000000"}`.
The float string is a bit pattern, not a hexadecimal floating-point literal.
Decode to `u64`, then bit-cast, not integer-to-float conversion. Keep signed zero.
JSON is ASCII-escaped (`ensure_ascii=True`): non-BMP characters may be spelled as
paired JSON `\u` escapes, which decode to one Unicode scalar value. Repr strings
are opaque JSON strings, not expressions to evaluate.

### NaNs, hashing, and integer representation

V5 applies both to float operands constructed from random bits and to encoded
results: every NaN payload is replaced with quiet NaN
`7ff8000000000000` or `fff8000000000000`, **preserving its sign**. Complex
components use the same rule. The success repr is still CPython's actual repr.
A Rust consumer should canonicalize observed float results before bit comparison,
including nested values; it must not compare NaNs with numeric `==`. All other
float bits are exact, including the signs of zero and infinity. The generator
inputs therefore never ask the runtime to preserve a noncanonical NaN payload.

Only numeric hashes are recorded. `hash(NaN)` is excluded because CPython uses
per-object identity and therefore cannot supply a deterministic expected number.
`str`/`bytes` hashes are excluded because they are salted. Int, bool, finite float,
and infinity hashes are deterministic on the pinned 64-bit oracle. Hash values
are typed ints; tests need not copy CPython's non-semantic identity behavior.
`numeric_hash_equal` separately asserts the required equal-numeric-key invariant.

Typed ints describe mathematical values, not storage tags. A Rust runtime check
must additionally enforce V3: results in `[-2**46, 2**46-1]` are immediate, and
other exact ints are bigints. V4 overflow must never silently produce a float.
Cancellation and exact division explicitly cross back into the immediate range.

## Operations

The following tables are normative. `a`, `b`, `c`, etc. mean decoded consecutive
members of `args`, never Python source strings. Every operation evaluates once
and returns its result or the raised exception class. No implicit conversion,
normalization, indexing adjustment, or exception suppression is performed by
the dispatcher. Python 3.14 semantics govern each expression.

### Operators, builtins, numeric conversion, and formatting

| Name | Arity | Exact expression |
|---|---:|---|
| `add` | 2 | `a + b` |
| `sub` | 2 | `a - b` |
| `mul` | 2 | `a * b` (including sequence repetition, with either operand order) |
| `truediv` | 2 | `a / b` |
| `floordiv` | 2 | `a // b` |
| `mod` | 2 | `a % b` |
| `divmod` | 2 | `divmod(a, b)` |
| `pow` | 2 | `a ** b`, equivalently two-argument builtin `pow(a, b)` |
| `pow_mod` | 3 | `pow(a, b, c)`, including negative-exponent modular inverse |
| `lshift` | 2 | `a << b` |
| `rshift` | 2 | `a >> b` |
| `and` | 2 | `a & b`, not logical `and` |
| `or` | 2 | `a \| b`, not logical `or` |
| `xor` | 2 | `a ^ b` |
| `eq` | 2 | `a == b` |
| `ne` | 2 | `a != b` |
| `lt` | 2 | `a < b` |
| `le` | 2 | `a <= b` |
| `gt` | 2 | `a > b` |
| `ge` | 2 | `a >= b` |
| `contains` | 2 | `b in a` (**container first**) |
| `getitem` | 2 | `a[b]` (integer indexing; slices use `slice`) |
| `invert` | 1 | `~a` |
| `neg` | 1 | `-a` |
| `abs` | 1 | `abs(a)` |
| `bool` | 1 | `bool(a)` |
| `bit_length` | 1 | `int.bit_length(a)` |
| `hash` | 1 | `hash(a)` |
| `numeric_hash_equal` | 3 | `hash(a) == hash(b) == hash(c)` |
| `repr` | 1 | `repr(a)` |
| `ascii` | 1 | `ascii(a)` |
| `str` | 1 | `str(a)` |
| `len` | 1 | `len(a)` |
| `int` | 1 | `int(a)` |
| `float` | 1 | `float(a)` (a float parser when `a` is str) |
| `int_parse` | 2 | `int(a, b)` (`a` is str, `b` is the base) |
| `round` | 1 | `round(a)` (no second argument) |
| `round_ndigits` | 2 | `round(a, b)` (explicit `None` is distinct from omitted argument in the record) |
| `format` | 2 | `format(a, b)` (`b` is the format-spec string) |
| `percent_format` | 2 | `a % b` (`a` is the str/bytes format template; tuple `b` is passed as one right operand, not unpacked by the dispatcher) |

Operator names are type-independent: `add` can be int arithmetic, mixed numeric
arithmetic, str concatenation, or bytes concatenation. Preserve exact argument
types. In particular, bool/bool bitwise results may be bool, but arithmetic can
return int. A `divmod` result is a typed tuple. A negative int exponent can return
float or raise; a negative-base fractional power can return complex.

### Text and binary methods

Every row below specifies operation names with prefixes `str.` and/or `bytes.`.
For example, the row `upper` for both domains defines exactly **two** names:
`str.upper` means `a.upper()` on str, and `bytes.upper` means `a.upper()` on bytes.
No other prefixes or method names are accepted. The receiver is always `args[0]`;
all remaining arguments are passed positionally and in order. Entries are
builtin str/bytes methods, not dynamic user-defined attribute calls.

| Method suffix(es) | Domains | Arity including receiver | Exact expression for each suffix `m` |
|---|---|---:|---|
| `upper`, `lower`, `title`, `capitalize`, `swapcase` | str, bytes | 1 | `a.m()` |
| `casefold` | str | 1 | `a.casefold()` |
| `isalpha`, `isdigit`, `isalnum`, `isspace`, `isupper`, `islower`, `istitle`, `isascii` | str, bytes | 1 | `a.m()` |
| `isdecimal`, `isnumeric`, `isidentifier`, `isprintable` | str | 1 | `a.m()` |
| `strip`, `lstrip`, `rstrip` | str, bytes | 2 | `a.m(b)` (`b` is chars or `None`, not a substring) |
| `split`, `rsplit` | str, bytes | 3 | `a.m(b, c)` (`b` is separator or `None`; `c` is maxsplit) |
| `splitlines` | str, bytes | 2 | `a.splitlines(b)` (`b` is keepends bool) |
| `join` | str, bytes | 2 | `a.join(b)` (`b` is the iterable; do not flatten it) |
| `partition`, `rpartition` | str, bytes | 2 | `a.m(b)` (`b` is separator) |
| `find`, `rfind`, `index`, `rindex`, `count` | str, bytes | 4 | `a.m(b, c, d)` (`b` is needle; `c`, `d` are start/end, including `None`) |
| `replace` | str, bytes | 4 | `a.replace(b, c, d)` (`b` old, `c` new, `d` count) |
| `startswith`, `endswith` | str, bytes | 4 | `a.m(b, c, d)` (`b` may be an affix tuple; `c`, `d` start/end) |
| `center`, `ljust`, `rjust` | str, bytes | 3 | `a.m(b, c)` (`b` width, `c` fillchar) |
| `zfill` | str, bytes | 2 | `a.zfill(b)` (`b` width) |
| `expandtabs` | str, bytes | 2 | `a.expandtabs(b)` (`b` tabsize) |
| `encode` | str | 3 | `a.encode(b, c)` (`b` encoding, `c` errors) |
| `decode` | bytes | 3 | `a.decode(b, c)` (`b` encoding, `c` errors) |

Invalid types, invalid single-character fills, empty separators, and failed
searches are intentional. Bytes search needles can be bytes or integer byte
values; out-of-range integers test errors. Unicode methods operate on code
points; bytes case/classification methods have ASCII rules. Codec names are
`utf-8`, `latin-1`, `ascii`, and deliberately unknown `not-a-codec`. Error policies
are `strict`, `ignore`, `replace`, and `backslashreplace`. No surrogate-producing
decode error policy is used, so every typed str remains scalar Unicode.

`str.format` is a separate name, not part of the method table. It has exactly
three arguments:

1. `a`: template str;
2. `b`: list of positional argument values;
3. `c`: list of two-element tuples `(keyword_name_str, value)`.

Its exact expression is `a.format(*b, **dict(c))`. Keyword names are unique in the
corpus, and the pairs are encoded as ordinary typed tuples, so the wire format
needs no dict type. Fields include positional/keyword lookup, indexing, attribute
lookup, nested format specs, `!s`/`!r`/`!a`, escaped braces and invalid templates.

### Slices, list mutation, and stable sorting

| Name | Arguments in order | Exact expression/procedure |
|---|---|---|
| `slice` | `a, b, c, d` | `a[slice(b, c, d)]` |
| `slice_indices` | `a, b, c, d` | `slice(a, b, c).indices(d)` (length **last**) |
| `list_assign` | `a, b, c, d, e` | `r = a.copy(); r[slice(b, c, d)] = e; return r` |
| `list_delete` | `a, b, c, d` | `r = a.copy(); del r[slice(b, c, d)]; return r` |
| `sorted_pairs` | `a, b` | `sorted(a, key=lambda pair: pair[0], reverse=b)` |

Start, stop and step are typed ints or `None`; zero step intentionally fails.
`slice_indices` also tests invalid negative lengths and arbitrarily large lengths
and endpoints; do not narrow its operands to machine-sized integers. List mutation
returns the final copy, not assignment's absent expression value. Inputs are
never modified. Extended-slice assignment tests both matching and mismatching
replacement lengths. `sorted_pairs` returns a list of the original typed pairs,
not their keys; reverse sorting must still preserve equal-key input order.
Some equal-key payloads are mutually unorderable, proving payloads are not used
as a tie breaker. An explicitly unorderable key pair records `TypeError`.

## Coverage and checked inventory

The integer pools emphasize `0`, `±1`, and both signs of `2**k + delta` for
`k = 46, 47, 53, 62, 63, 64` and `delta = -1, 0, 1`, plus signed random bigints.
Arithmetic includes zero divisors, negative shifts/exponents, modular inverses,
bigint cancellation, exact division, bool operands, and mixed operand order.
Float pools include both zeros, both infinities, signed canonical NaNs,
subnormals and normal/subnormal boundaries, near-`2**53` integers, floor/modulo
multiples and their bit-neighbours, and extreme exponents. Conversion vectors
cover powers of two and ten with neighbours, random bit-pattern repr, integer
parsing with bases `0, 2, 8, 10, 16`, Unicode digits, underscores and errors,
float spellings and errors, conversion overflow, and rounding including huge
`ndigits` and explicit `None`.

Formatting varies fill, all alignment modes, signs, alternate form, zero padding,
width, comma/underscore grouping, precision and the types
`b c d e E f F g G n o s x X %`. Both valid and invalid combinations are retained;
percent formatting has its own flags, star-width/precision and error cases.
Text pools include ASCII, Latin-1, BMP, astral, combining marks, casing expansions,
Unicode digit categories, control characters and line separators. Byte pools
include all 256 byte values, valid UTF-8 and malformed/truncated sequences.
Slicing covers every negative/zero/positive/omitted start, stop and step
combination. Small list/tuple ordering, repetition, mutation and stable sorting
are tested independently of text.

The following inventory is measured by running every generator twice under the
pinned oracle and comparing complete output bytes. Each file is well below
30 MB. Counts include intentional error cases and duplicates. Random seeds are
hexadecimal; a dash means the generator is a deterministic Cartesian grid.

| Generator | Seed | Cases | Output bytes |
|---|---|---:|---:|
| `gen_bytes_methods.py` | — | 24,288 | 4,986,563 |
| `gen_bytes_sequences.py` | — | 17,716 | 3,133,627 |
| `gen_conversions.py` | `C0A7` | 34,526 | 6,741,803 |
| `gen_float_arithmetic.py` | `F10A7` | 35,551 | 6,012,296 |
| `gen_formatting.py` | `F04A7` | 11,393 | 1,674,701 |
| `gen_int_arithmetic.py` | `1A71` | 35,004 | 6,370,573 |
| `gen_int_bits.py` | `B175` | 31,502 | 5,103,035 |
| `gen_mixed_hash.py` | `A11CE` | 36,489 | 6,503,338 |
| `gen_sequences.py` | `51CE` | 25,550 | 6,872,581 |
| `gen_str_methods.py` | — | 34,050 | 6,055,282 |
| `gen_str_sequences.py` | — | 18,911 | 3,205,949 |

**Total: 304,980 cases across 123 operation names.** All outputs were byte-identical
across two fresh oracle processes per script. The largest file is 6,872,581 bytes.
The final two-run generation plus full JSON/schema validation completed in
approximately 4.5 seconds on the development machine; no Rust tooling was run.
