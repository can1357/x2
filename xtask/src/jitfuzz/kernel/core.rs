//! Small operations that keep traces short enough to compile alongside a larger family.

use super::{Family, Input, MASK};

/// One cheap operation and a change of path or representation after warmup.
pub(super) const FAMILIES: &[Family] = &[
    Family {
        name: "alias",
        py: (
            "a, b = [0, 0], [1, 1]",
            r"if i == pivot: b = a
a[i & 1] = x
b[i & 1] = y
v = a[i & 1]",
        ),
        ts: (
            "const a = [0, 0]; let b = [1, 1];",
            r"if (i === pivot) b = a;
a[i & 1] = x;
b[i & 1] = y;
v = a[i & 1];",
        ),
        eval: |Input { x, y, i, pivot, .. }, _| if i < pivot { x } else { y },
    },
    Family {
        name: "dispatch",
        py: (
            r"class A:
    def f(self, n): return n ^ 7
class B(A):
    def f(self, n): return (n + 17) & 2147483647
obj = A()",
            r"if i == pivot: obj = B()
v = obj.f(x)",
        ),
        ts: (
            r"class A { f(n: number) { return n ^ 7; } }
class B extends A { f(n: number) { return (n + 17) & 2147483647; } }
let obj: A = new A();",
            r"if (i === pivot) obj = new B();
v = obj.f(x);",
        ),
        eval: |Input { x, i, pivot, .. }, _| if i < pivot { x ^ 7 } else { (x + 17) & MASK },
    },
    Family {
        name: "closure",
        py: (
            r"def make(s):
    def step(n):
        nonlocal s
        s ^= n
        return s
    return step
f = make(0)",
            r"if i == pivot: f = make(z)
v = f(x)",
        ),
        ts: (
            r"function make(s: number) { return (n: number) => s ^= n; }
let f = make(0);",
            r"if (i === pivot) f = make(z);
v = f(x);",
        ),
        eval: |Input { x, z, i, pivot, .. }, state| {
            if i == pivot {
                state[0] = z;
            }
            state[0] ^= x;
            state[0]
        },
    },
    Family {
        name: "float",
        py: (
            "scale = 2",
            r"if i == pivot: scale = 0.5
v = int(x * scale + y) & 2147483647",
        ),
        ts: (
            "let scale = 2;",
            r"if (i === pivot) scale = 0.5;
v = (x * scale + y) & 2147483647;",
        ),
        eval: |Input { x, y, i, pivot, .. }, _| {
            let scaled = if i < pivot { x * 2 } else { x / 2 };
            scaled.wrapping_add(y) & MASK
        },
    },
    Family {
        name: "wide",
        py: (
            "base = 0",
            r"if i == pivot: base = 1 << 46
v = (((base + x) * 65537) >> 32) & 2147483647",
        ),
        ts: (
            "let base = 0n;",
            r"if (i === pivot) base = 1n << 46n;
v = Number((((base + BigInt(x)) * 65537n) >> 32n) & 2147483647n);",
        ),
        eval: |Input { x, i, pivot, .. }, _| {
            let delta = if i < pivot { 0 } else { 1_u64 << 46 };
            ((((delta + u64::from(x)) * 65537) >> 32) as u32) & MASK
        },
    },
    Family {
        name: "throw",
        py: (
            "",
            r"try:
    if i == pivot: raise ValueError(y)
    v = x
except ValueError as e:
    v = e.args[0]
finally:
    v ^= z",
        ),
        ts: (
            "",
            r"v = x;
try {
  if (i === pivot) throw y;
} catch (e) {
  v = Number(e);
} finally {
  v ^= z;
}",
        ),
        eval: |Input {
                   x, y, z, i, pivot, ..
               },
               _| if i == pivot { y ^ z } else { x ^ z },
    },
    Family {
        name: "text",
        py: (
            r"def read(a, j):
    return a if isinstance(a, int) else ord(a[j % len(a)])",
            "v = read(x if i < pivot else 'aλ日', i)",
        ),
        ts: (
            r"function read(a: string | number, j: number) {
  return typeof a === 'number' ? a : a.charCodeAt(j % a.length);
}",
            "v = read(i < pivot ? x : 'aλ日', i);",
        ),
        eval: |Input { x, i, pivot, .. }, _| {
            if i < pivot {
                x
            } else {
                [97, 955, 26085][i as usize % 3]
            }
        },
    },
    Family {
        name: "nested",
        py: (
            "",
            r"v = x
for j in range((y & 7) + 1):
    if i == pivot and j == 1: break
    v = ((v * 33) ^ j) & 2147483647",
        ),
        ts: (
            "",
            r"v = x;
for (let j = 0; j <= (y & 7); j++) {
  if (i === pivot && j === 1) break;
  v = ((v * 33) ^ j) & 2147483647;
}",
        ),
        eval: |Input { x, y, i, pivot, .. }, _| {
            let mut v = x;
            for j in 0..=(y & 7) {
                if i == pivot && j == 1 {
                    break;
                }
                v = (v.wrapping_mul(33) ^ j) & MASK;
            }
            v
        },
    },
];
