# Value representation

Covers PLAN.md §2.2: value representation.

Crates that must obey this contract: `abi`, `gc`, `objects`, `compiler`, `vm`, `builtins`, and all other crates handling `Value`.

Supporting research: `reports/01-value-repr-numbers.md` §3, §4.2, §4.6–4.7; compiled seed: `blueprint/proto.rs`. PLAN.md wins wherever research disagrees.

Compiled and tested in `blueprint/proto.rs`.

```text
float      any u64 below 0xfff8_8000_0000_0000, stored raw
tagged     0xfff8_0000_0000_0000 | k << 47 | payload47

k   name      payload                                  notes
1   INT       signed 47-bit, [-2^46, 2^46-1]           decode: ((w << 17) as i64) >> 17
2   BOOL      0 / 1                                    is_int_or_bool: (w >> 47) - tag17(INT) <= 1
3   NONE      0
4   SPECIAL   0 Unbound, 1 NoSelf, 2 Missing, 3 Err,   Unbound/NoSelf/Missing/Err never reach Python code
              4 Ellipsis, 5 NotImplemented
5-7 reserved
8   OBJ       address   any heap object without its own kind: instances, subclasses of
                        builtins, types, modules, boxed everything-else
9   STR       address   exact str
10  LIST      address   exact list
11  DICT      address   exact dict
12  TUPLE     address   exact tuple
13  BIGINT    address   exact int outside the INT range
14  FUNC      address   exact Python function
15  reserved
```

Rules:

- **V1 heap test.** `w >= 0xfffc_0000_0000_0000` ⇔ heap pointer. The GC uses this one compare.
- **V2 exactness is permanent.** An object's kind is chosen at allocation and never changes. This is sound because CPython rejects `__class__` assignment to or from exact builtins: on 3.14.6, list, dict, str, tuple, int and function all raise `TypeError` in both directions, and `FunctionType` can't be subclassed. Modules allow it, so modules are always `OBJ`. Exact-type fast paths are a single compare of `w >> 47`; no header load.
- **V3 ints are canonical.** An int in the INT range is always immediate; a `BIGINT` never holds such a value. Arithmetic results are demoted. So int equality on two immediates is bit equality.
- **V4 int overflow.** Add/sub shift both payloads left by 17 and use the CPU overflow flag (`int_add` in the prototype: `lsl; adds; b.vs; orr` on arm64). Multiply sign-extends, uses `checked_mul`, then range-checks. Overflow goes to the bigint slow path, never to float.
- **V5 NaNs are canonical.** `Value::from_f64` reduces every NaN to `0x7ff8…0` (sign kept). Every float entering from outside arithmetic (parsing, `struct`, `float.fromhex`, libm wrappers) goes through it. Arithmetic on canonical values stays outside the tagged range (asserted in the prototype).
- **V6 `is`** is bit equality. Identity of ints, floats and other immediates therefore differs from CPython; the corpus never tests it. `id()` of a heap object is its address; of an immediate, a value derived from its bits with a nonzero low nibble.
- **V7 addresses fit 47 bits.** The allocator maps memory only below `2^47` (hinted `mmap`, verify, retry; see LuaJIT `lj_alloc.c:99-108`), and exposes provenance once per mapping. `Value::as_ptr` uses `core::ptr::with_exposed_provenance_mut`.
- **V8 accessors only.** Nothing outside `crates/abi` shifts or masks a `Value`.
