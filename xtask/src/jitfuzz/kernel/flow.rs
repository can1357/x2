//! Control flow through language protocols, including user code without an explicit call site.

use std::fmt::NumBuffer;

use super::{Family, Input, MASK};

/// These operations can run in ordinary functions or inside a suspended frame.
pub(super) const FAMILIES: &[Family] = &[
    Family {
        name: "iterator",
        py: (
            r"class F_Iter:
    def __init__(self, value):
        self.value = value
        self.pos = 0
    def __iter__(self): return self
    def __next__(self):
        self.pos += 1
        if self.pos > 4: raise StopIteration
        return self.value ^ self.pos",
            r"f_iter = F_Iter(x)
v = 0
for f_item in f_iter:
    v = (v * 5 + f_item) & 2147483647
    if i >= pivot and f_iter.pos > (z & 3): break
v ^= next(f_iter, salt)
v ^= f_iter.pos << 16",
        ),
        ts: (
            r"class F_Iter {
  pos = 0;
  value: number;
  constructor(n: number) { this.value = n; }
  [Symbol.iterator]() { return this; }
  next(): IteratorResult<number, number> {
    this.pos++;
    if (this.pos > 4) return { done: true, value: salt };
    return { done: false, value: this.value ^ this.pos };
  }
}",
            r"const f_iter = new F_Iter(x);
v = 0;
for (const f_item of f_iter) {
  v = (v * 5 + f_item) & 2147483647;
  if (i >= pivot && f_iter.pos > (z & 3)) break;
}
v ^= f_iter.next().value;
v ^= f_iter.pos << 16;",
        ),
        eval: |Input {
                   x,
                   z,
                   i,
                   pivot,
                   salt,
                   ..
               },
               _| {
            let stop = if i < pivot { 4 } else { (z & 3) + 1 };
            let v = (1..=stop).fold(0_u32, |v, j| v.wrapping_mul(5).wrapping_add(x ^ j) & MASK);
            let pos = if i < pivot { 6 } else { stop + 1 };
            let next = if pos > 4 { salt } else { x ^ pos };
            v ^ next ^ (pos << 16)
        },
    },
    Family {
        name: "unwind",
        py: (
            r"class F_Scope:
    def __enter__(self):
        self.events = 1
        return self
    def __exit__(self, typ, val, tb):
        self.events = self.events * 10 + (2 if typ is None else 3)
        return typ is KeyError
def f_work(scope, n, action):
    with scope as s:
        try:
            if action == 1: raise KeyError(n)
            if action == 2: raise ValueError(n)
            return n
        finally:
            s.events = s.events * 10 + 4
    return n ^ salt
f_scope = F_Scope()",
            r"try:
    v = f_work(f_scope, x, 0 if i < pivot else 1 + (i & 1))
except ValueError as f_error:
    v = f_error.args[0] ^ y
v ^= f_scope.events",
        ),
        ts: (
            r"const f_scope = { events: 0 };
function f_work(n: number, action: number) {
  f_scope.events = 1;
  let failed = false;
  try {
    try {
      if (action) throw { n, action };
      return n;
    } finally {
      f_scope.events = f_scope.events * 10 + 4;
    }
  } catch (e) {
    failed = true;
    if (action !== 1) throw e;
  } finally {
    f_scope.events = f_scope.events * 10 + (failed ? 3 : 2);
  }
  return n ^ salt;
}",
            r"try {
  v = f_work(x, i < pivot ? 0 : 1 + (i & 1));
} catch (f_error) {
  if (!(f_error instanceof Object) || !('n' in f_error)) throw f_error;
  v = Number(f_error.n) ^ y;
}
v ^= f_scope.events;",
        ),
        eval: |Input {
                   x,
                   y,
                   i,
                   pivot,
                   salt,
                   ..
               },
               _| {
            // The scope observes enter (1), finally (4), then normal (2) or exceptional (3) exit.
            let events = if i < pivot { 142 } else { 143 };
            let result = if i < pivot {
                x
            } else if i & 1 == 0 {
                x ^ salt
            } else {
                x ^ y
            };
            result ^ events
        },
    },
    Family {
        name: "loop-cleanup",
        py: (
            "f_path = 0",
            r"f_path ^= x
f_skip = 0 if i < pivot else 1 + (x & y & 1)
f_stop = 0 if i < pivot else 2 + (x & 1)
f_pos = 0
while f_pos < 4:
    f_pos += 1
    try:
        try:
            if f_pos == f_skip: continue
            if f_pos == f_stop: break
            f_path = (f_path * 5 + 1) & 2147483647
        finally:
            f_path = (f_path * 5 + 2) & 2147483647
    finally:
        f_path = (f_path * 5 + 3) & 2147483647
    f_path = (f_path * 5 + 4) & 2147483647
v = f_path",
        ),
        ts: (
            "let f_path = 0;",
            r"f_path ^= x;
const f_skip = i < pivot ? 0 : 1 + (x & y & 1);
const f_stop = i < pivot ? 0 : 2 + (x & 1);
let f_pos = 0;
while (f_pos < 4) {
  f_pos++;
  try {
    try {
      if (f_pos === f_skip) continue;
      if (f_pos === f_stop) break;
      f_path = (f_path * 5 + 1) & 2147483647;
    } finally {
      f_path = (f_path * 5 + 2) & 2147483647;
    }
  } finally {
    f_path = (f_path * 5 + 3) & 2147483647;
  }
  f_path = (f_path * 5 + 4) & 2147483647;
}
v = f_path;",
        ),
        eval: |Input { x, y, i, pivot, .. }, state| {
            let mut path = state[0] ^ x;
            let visits = if i < pivot { 4 } else { 2 + (x & 1) };
            for pos in 1..=visits {
                // Both transfers append only the two cleanup digits (23 in base 5).
                // A fallthrough appends the whole word 1234.
                let transfer = i >= pivot && (pos == 1 + (x & y & 1) || pos == visits);
                let (scale, word) = if transfer { (25, 13) } else { (625, 194) };
                path = path.wrapping_mul(scale).wrapping_add(word) & MASK;
            }
            state[0] = path;
            path
        },
    },
    Family {
        name: "return-override",
        py: (
            r"f_acc = 0
def f_choose(n, mode):
    nonlocal f_acc
    try:
        try:
            f_acc = (f_acc * 3 + n) & 65535
            if mode & 1: raise ValueError(f_acc)
            return f_acc
        finally:
            f_acc = (f_acc * 7 + salt) & 65535
            if mode & 2: return f_acc
            if mode == 4: raise ValueError(f_acc)
    finally:
        f_acc = (f_acc * 11 + mode) & 65535",
            r"try:
    v = f_choose(x, 0 if i < pivot else 1 + ((i + salt) & 3))
except ValueError as f_error:
    v = f_error.args[0] ^ y
v ^= f_acc << 15",
        ),
        ts: (
            r"let f_acc = 0;
function f_choose(n: number, mode: number) {
  try {
    try {
      f_acc = (f_acc * 3 + n) & 65535;
      if (mode & 1) throw f_acc;
      return f_acc;
    } finally {
      f_acc = (f_acc * 7 + salt) & 65535;
      if (mode & 2) return f_acc;
      if (mode === 4) throw f_acc;
    }
  } finally {
    f_acc = (f_acc * 11 + mode) & 65535;
  }
}",
            r"try {
  v = f_choose(x, i < pivot ? 0 : 1 + ((i + salt) & 3));
} catch (f_error) {
  if (typeof f_error !== 'number') throw f_error;
  v = f_error ^ y;
}
v ^= f_acc << 15;",
        ),
        eval: |Input {
                   x,
                   y,
                   i,
                   pivot,
                   salt,
                   ..
               },
               state| {
            let mode = if i < pivot { 0 } else { 1 + ((i + salt) & 3) };
            let body = (state[0] * 3 + x) & 65535;
            let cleanup = (body * 7 + salt) & 65535;
            state[0] = (cleanup * 11 + mode) & 65535;
            let result = match mode {
                0 => body,
                1 => body ^ y,
                2 | 3 => cleanup,
                _ => cleanup ^ y,
            };
            result ^ (state[0] << 15)
        },
    },
    Family {
        name: "reraise",
        py: (
            "f_code = 0",
            r"f_payload = x ^ f_code
try:
    if i < pivot:
        v = f_payload
    else:
        f_original = ValueError(f_payload)
        try:
            raise f_original
        except ValueError as f_outer:
            try:
                raise ValueError(f_outer.args[0] ^ z)
            except ValueError as f_inner:
                f_code = (f_code * 5 + f_inner.args[0]) & 65535
            if (i - pivot) & 1: raise ValueError(f_code)
            raise
except ValueError as f_seen:
    v = f_seen.args[0] ^ (salt if f_seen is f_original else y)
finally:
    f_code = (f_code * 11 + y) & 65535
v ^= f_code << 15",
        ),
        ts: (
            r"class F_Fault {
  n: number;
  constructor(n: number) { this.n = n; }
}
let f_code = 0;",
            r"const f_payload = x ^ f_code;
let f_original: F_Fault | undefined;
try {
  if (i < pivot) {
    v = f_payload;
  } else {
    f_original = new F_Fault(f_payload);
    try {
      throw f_original;
    } catch (f_fault) {
      if (!(f_fault instanceof F_Fault)) throw f_fault;
      try {
        throw new F_Fault(f_fault.n ^ z);
      } catch (f_fault) {
        if (!(f_fault instanceof F_Fault)) throw f_fault;
        f_code = (f_code * 5 + f_fault.n) & 65535;
      }
      if ((i - pivot) & 1) throw new F_Fault(f_code);
      throw f_fault;
    }
  }
} catch (f_seen) {
  if (!(f_seen instanceof F_Fault)) throw f_seen;
  v = f_seen.n ^ (f_seen === f_original ? salt : y);
} finally {
  f_code = (f_code * 11 + y) & 65535;
}
v ^= f_code << 15;",
        ),
        eval: |Input {
                   x,
                   y,
                   z,
                   i,
                   pivot,
                   salt,
               },
               state| {
            let payload = x ^ state[0];
            let result = if i >= pivot {
                state[0] = (state[0] * 5 + (payload ^ z)) & 65535;
                if (i - pivot) & 1 == 0 {
                    payload ^ salt
                } else {
                    state[0] ^ y
                }
            } else {
                payload
            };
            state[0] = (state[0] * 11 + y) & 65535;
            result ^ (state[0] << 15)
        },
    },
    Family {
        name: "catch-cell",
        py: (
            r"def f_capture(n, key, late):
    mark = n
    def read(b):
        nonlocal n
        n = (n * 5 + b) & 65535
        try:
            return mark ^ n
        except NameError:
            return key ^ n
    try:
        if late: raise ValueError(key)
        return read
    except ValueError as mark:
        n ^= mark.args[0]
        return read
    finally:
        n = (n * 7) & 65535
f_read = f_capture(0, 0, False)",
            r"if i >= pivot and not ((i - pivot) & 3):
    f_read = f_capture(x, y, True)
v = f_read(z)",
        ),
        ts: (
            r"function f_capture(n: number, key: number, late: boolean) {
  const mark = n;
  try {
    if (late) throw key;
    return (b: number) => mark ^ (n = (n * 5 + b) & 65535);
  } catch (mark) {
    if (typeof mark !== 'number') throw mark;
    n ^= mark;
    return (b: number) => mark ^ (n = (n * 5 + b) & 65535);
  } finally {
    n = (n * 7) & 65535;
  }
}
let f_read = f_capture(0, 0, false);",
            r"if (i >= pivot && !((i - pivot) & 3)) {
  f_read = f_capture(x, y, true);
}
v = f_read(z);",
        ),
        eval: |Input {
                   x, y, z, i, pivot, ..
               },
               state| {
            if i >= pivot && (i - pivot) & 3 == 0 {
                // Python clears the exception cell, so read uses key. JS retains
                // the shadowing catch parameter. Both see the finalizer's write.
                state[0] = (x ^ y).wrapping_mul(7) & 65535;
                state[1] = y;
            }
            state[0] = (state[0] * 5 + z) & 65535;
            state[1] ^ state[0]
        },
    },
    Family {
        name: "short-circuit",
        py: (
            r"f_count = f_left = f_right = 0
def f_touch(n):
    nonlocal f_count
    f_count = (f_count * 13 + n) & 65535
    return f_count & 31",
            r"f_gate = i < pivot or ((i - pivot) & 1)
f_pick = (f_gate and (f_left := f_touch(x))) or ((f_right := f_touch(y)) and f_touch(z))
v = (f_count << 15) | (f_left << 10) | (f_right << 5) | f_pick",
        ),
        ts: (
            r"let f_count = 0, f_left = 0, f_right = 0;
function f_touch(n: number) {
  f_count = (f_count * 13 + n) & 65535;
  return f_count & 31;
}",
            r"const f_gate = i < pivot || ((i - pivot) & 1);
const f_pick = (f_gate && (f_left = f_touch(x))) || ((f_right = f_touch(y)) && f_touch(z));
v = (f_count << 15) | (f_left << 10) | (f_right << 5) | f_pick;",
        ),
        eval: |Input {
                   x, y, z, i, pivot, ..
               },
               state| {
            let [count, left, right, ..] = state;
            let mut touch = |n| {
                *count = (*count * 13 + n) & 65535;
                *count & 31
            };
            let mut pick = if i < pivot || (i - pivot) & 1 != 0 {
                *left = touch(x);
                *left
            } else {
                0
            };
            if pick == 0 {
                *right = touch(y);
                if *right != 0 {
                    pick = touch(z);
                }
            }
            (*count << 15) | (*left << 10) | (*right << 5) | pick
        },
    },
    Family {
        name: "pattern",
        py: (
            "",
            r"f_data = [x, y] if i < pivot else [z, x, y, i]
match f_data:
    case [f_a, f_b]:
        v = f_a ^ f_b
    case [f_a, *f_rest, f_b] if f_a & salt:
        v = f_rest[0] ^ f_b
    case [_, _, f_val, _]:
        v = f_val ^ salt",
        ),
        ts: (
            "",
            r"const f_data = i < pivot ? [x, y] : [z, x, y, i];
const [f_a, f_b, ...f_rest] = f_data;
switch (f_rest.length) {
  case 0: v = f_a ^ f_b; break;
  default: v = (f_a & salt) ? f_b ^ f_rest[1] : f_rest[0] ^ salt;
}",
        ),
        eval: |Input {
                   x,
                   y,
                   z,
                   i,
                   pivot,
                   salt,
               },
               _| {
            if i < pivot {
                x ^ y
            } else if z & salt != 0 {
                x ^ i
            } else {
                y ^ salt
            }
        },
    },
    Family {
        name: "unicode",
        py: (
            r"f_words = ('x', 'λ', '日', '\U0001d11e')",
            r"f_word = f'{f_words[x & 3]}{f_words[i & 3]}:{y & 255}'
if i >= pivot: f_word = f_word.replace(':', f_words[z & 3])
v = salt
for f_ch in f_word:
    v = (v * 31 + ord(f_ch)) & 2147483647",
        ),
        ts: (
            r"const f_words = ['x', 'λ', '日', '\u{1d11e}'];",
            r"let f_word = `${f_words[x & 3]}${f_words[i & 3]}:${y & 255}`;
if (i >= pivot) f_word = f_word.replace(':', f_words[z & 3]);
v = salt;
for (const f_ch of f_word) v = (v * 31 + f_ch.codePointAt(0)!) & 2147483647;",
        ),
        eval: |Input {
                   x,
                   y,
                   z,
                   i,
                   pivot,
                   salt,
               },
               _| {
            let code = |n: u32| [120, 955, 26085, 0x1d11e][n as usize & 3];
            let chars = [code(x), code(i), if i < pivot { 58 } else { code(z) }];
            let mut digits = NumBuffer::new();
            chars
                .into_iter()
                .chain((y & 255).format_into(&mut digits).bytes().map(u32::from))
                .fold(salt, |v, ch| v.wrapping_mul(31).wrapping_add(ch) & MASK)
        },
    },
];
