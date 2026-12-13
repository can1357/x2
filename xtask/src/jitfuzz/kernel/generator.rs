//! Suspension, delegation and unwinding. The observation includes values seen on both sides
//! of a yield, completion status and cleanup effects, not just the generator's last value.

use super::{Family, Input, MASK};

/// Model the delegated actor's protocol without using a host generator. `left` counts
/// suspended input sites, not calls: starting, closing and completing are distinct actions.
const fn protocol(input: Input, state: &mut [u32; 8]) -> u32 {
    let Input {
        x,
        y,
        z,
        i,
        pivot,
        salt,
    } = input;
    let [left, value, log, ..] = state;
    let action = if i < pivot { 7 } else { (z ^ i ^ salt) & 7 };
    let observed = if *left == 0 {
        *left = 3;
        *value = x ^ salt;
        *value
    } else if action == 0 {
        *left = 0;
        z
    } else {
        *value = match action {
            1 | 2 => *value ^ y,
            3 | 4 => (*value + salt) & MASK,
            _ => (*value + x) & MASK,
        };
        *left -= 1;
        if *left == 0 { *value ^ salt } else { *value }
    };
    if *left == 0 {
        // Both normal exhaustion and explicit close unwind the inner frame before the outer.
        *log = log.wrapping_mul(25).wrapping_add(7) & MASK;
    }
    observed ^ *log
}

/// Synchronous producers and consumers with different lifetime and resumption patterns.
pub(super) const FAMILIES: &[Family] = &[
    Family {
        name: "protocol",
        py: (
            r"g_log = 0
def g_actor(s):
    nonlocal g_log
    try:
        for _ in range(3):
            try:
                arg = yield s
            except KeyError as exc:
                s ^= exc.args[0]
            else:
                s = (s + (salt if arg is None else arg)) & 2147483647
        return s
    finally:
        g_log = (g_log * 5 + 1) & 2147483647
def g_forward(n):
    nonlocal g_log
    try:
        return (yield from g_actor(n)) ^ salt
    finally:
        g_log = (g_log * 5 + 2) & 2147483647
g_live = None",
            r"g_op = 7 if i < pivot else (z ^ i ^ salt) & 7
if g_live is None:
    g_live = g_forward(x ^ salt)
    v = next(g_live)
elif g_op == 0:
    g_live.close()
    v = next(g_live, z)
    g_live = None
else:
    try:
        if g_op <= 2: v = g_live.throw(KeyError(y))
        elif g_op <= 4: v = next(g_live)
        else: v = g_live.send(x)
    except StopIteration as g_result:
        v = g_result.value
        g_live = None
v ^= g_log",
        ),
        ts: (
            r"let g_log = 0;
function* g_actor(s: number): Generator<number, number, number | undefined> {
  try {
    for (let j = 0; j < 3; j++) {
      try {
        const arg = yield s;
        s = (s + (arg ?? salt)) & 2147483647;
      } catch (e) {
        s ^= Number(e);
      }
    }
    return s;
  } finally {
    g_log = (g_log * 5 + 1) & 2147483647;
  }
}
function* g_forward(n: number): Generator<number, number, number | undefined> {
  try {
    return (yield* g_actor(n)) ^ salt;
  } finally {
    g_log = (g_log * 5 + 2) & 2147483647;
  }
}
let g_live: Generator<number, number, number | undefined> | undefined;",
            r"const g_op = i < pivot ? 7 : (z ^ i ^ salt) & 7;
if (!g_live) {
  g_live = g_forward(x ^ salt);
  v = g_live.next().value;
} else {
  const g_result = g_op === 0 ? g_live.return(z)
    : g_op <= 2 ? g_live.throw(y)
    : g_op <= 4 ? g_live.next() : g_live.next(x);
  v = g_result.value;
  if (g_result.done) g_live = undefined;
}
v ^= g_log;",
        ),
        eval: protocol,
    },
    Family {
        name: "send",
        py: (
            r"def g_cell(s):
    while True:
        incoming = yield s
        s = ((s * 17) ^ incoming) & 2147483647
g_pair = (g_cell(salt), g_cell(salt + 1))
g_first = next(g_pair[0]) + next(g_pair[1])",
            r"g_index = 0 if i < pivot else (i ^ z) & 1
v = g_pair[g_index].send(x ^ y) ^ g_first",
        ),
        ts: (
            r"function* g_cell(s: number): Generator<number, never, number> {
  while (true) {
    const incoming = yield s;
    s = ((s * 17) ^ incoming) & 2147483647;
  }
}
const g_pair = [g_cell(salt), g_cell(salt + 1)];
const g_first = g_pair[0].next().value + g_pair[1].next().value;",
            r"const g_index = i < pivot ? 0 : (i ^ z) & 1;
v = g_pair[g_index].next(x ^ y).value ^ g_first;",
        ),
        eval: |Input {
                   x,
                   y,
                   z,
                   i,
                   pivot,
                   salt,
               },
               cells| {
            if i == 0 {
                cells[0] = salt;
                cells[1] = salt + 1;
            }
            let index = if i < pivot { 0 } else { (i ^ z) & 1 };
            let cell = &mut cells[index as usize];
            *cell = (cell.wrapping_mul(17) ^ x ^ y) & MASK;
            *cell ^ (salt * 2 + 1)
        },
    },
    Family {
        name: "delegate",
        py: (
            r"def g_tree(depth, n):
    if not depth:
        sent = yield n
        return n ^ sent
    child = yield from g_tree(depth - 1, n ^ depth)
    yield child
    return (child + depth) & 2147483647",
            r"g_tree_it = g_tree(1 + ((i ^ salt) & 3), x)
v = next(g_tree_it)
try:
    g_node = g_tree_it.send(y)
    while True:
        v = (v * 33 + g_node) & 2147483647
        g_node = next(g_tree_it)
except StopIteration as g_stop:
    v ^= g_stop.value
v ^= next(g_tree_it, salt)",
        ),
        ts: (
            r"function* g_tree(depth: number, n: number): Generator<number, number, number> {
  if (!depth) {
    const sent = yield n;
    return n ^ sent;
  }
  const child = yield* g_tree(depth - 1, n ^ depth);
  yield child;
  return (child + depth) & 2147483647;
}",
            r"const g_tree_it = g_tree(1 + ((i ^ salt) & 3), x);
v = g_tree_it.next().value;
let g_node = g_tree_it.next(y);
while (!g_node.done) {
  v = (v * 33 + g_node.value) & 2147483647;
  g_node = g_tree_it.next();
}
v ^= g_node.value;
if (g_tree_it.next().done) v ^= salt;",
        ),
        eval: |Input { x, y, i, salt, .. }, _| {
            let depth = 1 + ((i ^ salt) & 3);
            let mut v = (1..=depth).fold(x, |n, d| n ^ d);
            let mut child = v ^ y;
            for d in 1..=depth {
                v = v.wrapping_mul(33).wrapping_add(child) & MASK;
                child = (child + d) & MASK;
            }
            v ^ child ^ salt
        },
    },
    Family {
        name: "inject",
        py: (
            r"def g_guard(n):
    try:
        arg = yield n
        return n ^ arg
    except KeyError as exc:
        return (n + exc.args[0]) & 2147483647
    finally:
        yield n ^ salt",
            r"g_guard_it = g_guard(x)
v = next(g_guard_it)
if i == pivot or (i > pivot and z & 1):
    g_last = g_guard_it.throw(KeyError(y))
else:
    g_last = g_guard_it.send(y)
v = (v * 17 + g_last) & 2147483647
try:
    next(g_guard_it)
except StopIteration as g_end:
    v ^= g_end.value",
        ),
        ts: (
            r"function* g_guard(n: number): Generator<number, number, number> {
  try {
    const arg = yield n;
    return n ^ arg;
  } catch (e) {
    return (n + Number(e)) & 2147483647;
  } finally {
    yield n ^ salt;
  }
}",
            r"const g_guard_it = g_guard(x);
v = g_guard_it.next().value;
const g_last = (i === pivot || (i > pivot && (z & 1))) ? g_guard_it.throw(y) : g_guard_it.next(y);
v = (v * 17 + g_last.value) & 2147483647;
const g_end = g_guard_it.next();
if (g_end.done) v ^= g_end.value;",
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
            let returned = if i == pivot || (i > pivot && z & 1 != 0) {
                (x + y) & MASK
            } else {
                x ^ y
            };
            (x.wrapping_mul(17).wrapping_add(x ^ salt) & MASK) ^ returned
        },
    },
    Family {
        name: "close",
        py: (
            r"g_log = 0
def g_rows(n):
    nonlocal g_log
    try:
        for j in range(5):
            yield n ^ j
        g_log = 1
    finally:
        g_log = g_log * 10 + 2
def g_outer(n):
    nonlocal g_log
    try:
        yield from g_rows(n)
    finally:
        g_log = g_log * 10 + 3",
            r"g_log = 0
g_limit = 5 if i < pivot else (y ^ salt) & 3
g_rows_it = g_outer(x)
v = 0
for g_j, g_item in enumerate(g_rows_it):
    v = (v * 7 + g_item) & 2147483647
    if g_j == g_limit: break
g_rows_it.close()
v ^= g_log
v ^= next(g_rows_it, salt)",
        ),
        ts: (
            r"let g_log = 0;
function* g_rows(n: number) {
  try {
    for (let j = 0; j < 5; j++) yield n ^ j;
    g_log = 1;
  } finally {
    g_log = g_log * 10 + 2;
  }
}
function* g_outer(n: number) {
  try { yield* g_rows(n); } finally { g_log = g_log * 10 + 3; }
}",
            r"g_log = 0;
const g_limit = i < pivot ? 5 : (y ^ salt) & 3;
const g_rows_it = g_outer(x);
let g_j = 0;
v = 0;
for (const g_item of g_rows_it) {
  v = (v * 7 + g_item) & 2147483647;
  if (g_j++ === g_limit) break;
}
v ^= g_log;
if (g_rows_it.next().done) v ^= salt;",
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
            let (len, log) = if i < pivot {
                (5, 123)
            } else {
                (1 + ((y ^ salt) & 3), 23)
            };
            let v = (0..len).fold(0_u32, |v, j| v.wrapping_mul(7).wrapping_add(x ^ j) & MASK);
            v ^ log ^ salt
        },
    },
    Family {
        name: "pipeline",
        py: (
            "",
            r"g_stream = ((x ^ j) for j in range(1 + (y & 7)) if (j + i) % 3)
g_hit = any((s & salt) == 0 for s in g_stream)
v = (sum(g_stream) + (z if g_hit else salt)) & 2147483647",
        ),
        ts: (
            r"function* g_filter(n: number, count: number, offset: number) {
  for (let j = 0; j < count; j++) if ((j + offset) % 3) yield n ^ j;
}",
            r"const g_stream = g_filter(x, 1 + (y & 7), i);
v = salt;
for (let s = g_stream.next(); !s.done; s = g_stream.next()) {
  if ((s.value & salt) === 0) { v = z; break; }
}
for (const s of g_stream) v = (v + s) & 2147483647;",
        ),
        eval: |Input {
                   x, y, z, i, salt, ..
               },
               _| {
            let mut stream = (0..=(y & 7))
                .filter(|&j| !(j + i).is_multiple_of(3))
                .map(|j| x ^ j);
            let start = if stream.any(|s| s & salt == 0) {
                z
            } else {
                salt
            };
            stream.fold(start, |v, s| (v + s) & MASK)
        },
    },
    Family {
        name: "yield-alias",
        py: (
            r"def g_boxes(n):
    box = [n]
    yield box
    box[0] ^= salt
    yield box
    yield box.copy()",
            r"g_boxes_it = g_boxes(x)
g_a = next(g_boxes_it)
g_a[0] ^= y
g_b, g_c = g_boxes_it
g_b[0] ^= z
v = (g_a[0] + g_c[0]) & 2147483647
if g_a is g_b and g_b is not g_c: v ^= salt",
        ),
        ts: (
            r"function* g_boxes(n: number): Generator<number[], void, void> {
  const box = [n];
  yield box;
  box[0] ^= salt;
  yield box;
  yield box.slice();
}",
            r"const g_boxes_it = g_boxes(x);
const g_record = g_boxes_it.next();
if (g_record.done) throw new Error('empty generator');
const g_a = g_record.value;
g_a[0] ^= y;
const [g_b, g_c] = g_boxes_it;
g_b[0] ^= z;
v = (g_a[0] + g_c[0]) & 2147483647;
if (g_a === g_b && g_b !== g_c) v ^= salt;",
        ),
        eval: |Input { x, y, z, salt, .. }, _| {
            let snapshot = x ^ y ^ salt;
            (((snapshot ^ z) + snapshot) & MASK) ^ salt
        },
    },
    // The usual inner next advances a different suspended frame. At the pivot its target
    // aliases the running caller; the rejected operation must leave both images intact.
    Family {
        name: "reenter",
        py: (
            r"def g_feed(n):
    while True:
        n = (n * 17 + salt) & 2147483647
        yield n
def g_fold(n):
    while True:
        try:
            if g_op == 0:
                item = next(g_target)
            elif g_op == 1:
                item = g_target.throw(KeyError(n))
            else:
                g_target.close()
                item = n
        except ValueError:
            item = n ^ g_op ^ salt
        n = ((n * 33 + item) & 2147483647) ^ x
        yield n
g_peer = g_feed(salt)
g_self = g_fold(salt + 1)",
            r"g_busy = i == pivot or (i > pivot and (z ^ i) & 1)
g_target = g_self if g_busy else g_peer
g_op = (i - pivot) % 3 if g_busy else 0
v = next(g_self)",
        ),
        ts: (
            r"let g_target: Generator<number, number, void>;
let g_op: number;
function* g_feed(n: number): Generator<number, number, void> {
  while (true) {
    n = (n * 17 + salt) & 2147483647;
    yield n;
  }
}
function* g_fold(n: number): Generator<number, number, void> {
  while (true) {
    let item: number;
    try {
      if (g_op === 0) item = g_target.next().value;
      else if (g_op === 1) item = g_target.throw(n).value;
      else item = g_target.return(n).value;
    } catch (e) {
      item = n ^ g_op ^ (e instanceof TypeError ? salt : 0);
    }
    n = ((n * 33 + item) & 2147483647) ^ x;
    yield n;
  }
}
const g_peer = g_feed(salt);
const g_self = g_fold(salt + 1);",
            r"const g_busy = i === pivot || (i > pivot && ((z ^ i) & 1));
g_target = g_busy ? g_self : g_peer;
g_op = g_busy ? (i - pivot) % 3 : 0;
v = g_self.next().value;",
        ),
        eval: |Input {
                   x,
                   z,
                   i,
                   pivot,
                   salt,
                   ..
               },
               state| {
            let [peer, acc, ..] = state;
            if i == 0 {
                *peer = salt;
                *acc = salt + 1;
            }
            let item = if i == pivot || (i > pivot && (z ^ i) & 1 != 0) {
                *acc ^ ((i - pivot) % 3) ^ salt
            } else {
                *peer = peer.wrapping_mul(17).wrapping_add(salt) & MASK;
                *peer
            };
            *acc = (acc.wrapping_mul(33).wrapping_add(item) & MASK) ^ x;
            *acc
        },
    },
    // An injected exception unwinds two delegates, then stays live across a yield in
    // the outer handler. A subsequent ordinary send must rethrow it to the consumer.
    Family {
        name: "delegate-escape",
        py: (
            r"g_log = 0
def g_leaf(n):
    nonlocal g_log
    try:
        arg = yield n
        return (n + arg) & 2147483647
    finally:
        g_log = g_log * 5 + 1
def g_bridge(n):
    nonlocal g_log
    try:
        return (yield from g_leaf(n)) ^ salt
    finally:
        g_log = g_log * 5 + 2
def g_scope(n):
    nonlocal g_log
    try:
        reply = yield from g_bridge(n)
    except KeyError as err:
        ack = yield err.args[0] ^ g_log
        g_log = (g_log * 5 + ack) & 2147483647
        raise
    ack = yield reply ^ g_log
    return reply ^ ack",
            r"g_log = 0
g_stack = g_scope(x)
v = next(g_stack)
if i == pivot or (i > pivot and z & 1):
    g_payload = KeyError(y)
    g_mid = g_stack.throw(g_payload)
else:
    g_mid = g_stack.send(y)
v = (v * 17 + g_mid) & 2147483647
try:
    g_stack.send(z)
except StopIteration as g_end:
    v ^= g_end.value
except KeyError as g_err:
    if g_err is not g_payload: raise
    v ^= g_err.args[0]
v ^= g_log",
        ),
        ts: (
            r"let g_log = 0;
function* g_leaf(n: number): Generator<number, number, number> {
  try {
    const arg = yield n;
    return (n + arg) & 2147483647;
  } finally {
    g_log = g_log * 5 + 1;
  }
}
function* g_bridge(n: number): Generator<number, number, number> {
  try {
    return (yield* g_leaf(n)) ^ salt;
  } finally {
    g_log = g_log * 5 + 2;
  }
}
function* g_scope(n: number): Generator<number, number, number> {
  let reply: number;
  try {
    reply = yield* g_bridge(n);
  } catch (e) {
    if (typeof e !== 'number') throw e;
    const ack = yield e ^ g_log;
    g_log = (g_log * 5 + ack) & 2147483647;
    throw e;
  }
  const ack = yield reply ^ g_log;
  return reply ^ ack;
}",
            r"g_log = 0;
const g_stack = g_scope(x);
v = g_stack.next().value;
const g_mid = i === pivot || (i > pivot && (z & 1)) ? g_stack.throw(y) : g_stack.next(y);
v = (v * 17 + g_mid.value) & 2147483647;
try {
  const g_end = g_stack.next(z);
  if (g_end.done) v ^= g_end.value;
} catch (g_err) {
  if (g_err !== y) throw g_err;
  v ^= y;
}
v ^= g_log;",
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
            let (reply, result, log) = if i == pivot || (i > pivot && z & 1 != 0) {
                (y, y, (35 + z) & MASK)
            } else {
                let value = ((x + y) & MASK) ^ salt;
                (value, value ^ z, 7)
            };
            (x.wrapping_mul(17).wrapping_add(reply ^ 7) & MASK) ^ result ^ log
        },
    },
    // Yielding during close rejects Python's close request but leaves the cleanup
    // suspended. JS exposes that same suspension as a non-final return() result.
    Family {
        name: "cleanup-resume",
        py: (
            r"g_mark = 0
def g_flush(n):
    nonlocal g_mark
    try:
        arg = yield n
        return n ^ arg
    finally:
        g_mark = (n * 3 + salt) & 2147483647
        stamp = yield g_mark
        g_mark = (g_mark * 5 + stamp) & 2147483647",
            r"g_flush_it = g_flush(x)
v = next(g_flush_it)
if i < pivot:
    g_mid = g_flush_it.send(y)
else:
    try:
        g_flush_it.close()
    except RuntimeError as g_err:
        if str(g_err) != 'generator ignored GeneratorExit': raise
        g_mid = g_mark
    else:
        raise AssertionError('missing cleanup yield')
if i > pivot and z & 1:
    g_flush_it.close()
    g_result = z
else:
    try:
        g_flush_it.send(z)
    except StopIteration as g_end:
        g_result = g_end.value
    except GeneratorExit:
        g_result = y
v = (((v ^ g_mid) * 17 + g_result) & 2147483647) ^ g_mark
v ^= next(g_flush_it, salt)",
        ),
        ts: (
            r"let g_mark = 0;
function* g_flush(n: number): Generator<number, number, number> {
  try {
    const arg = yield n;
    return n ^ arg;
  } finally {
    g_mark = (n * 3 + salt) & 2147483647;
    const stamp = yield g_mark;
    g_mark = (g_mark * 5 + stamp) & 2147483647;
  }
}",
            r"const g_flush_it = g_flush(x);
v = g_flush_it.next().value;
const g_mid = i < pivot ? g_flush_it.next(y) : g_flush_it.return(y);
if (g_mid.done) throw new Error('missing cleanup yield');
const g_last = i > pivot && (z & 1) ? g_flush_it.return(z) : g_flush_it.next(z);
if (!g_last.done) throw new Error('unfinished cleanup');
v = (((v ^ g_mid.value) * 17 + g_last.value) & 2147483647) ^ g_mark;
if (g_flush_it.next().done) v ^= salt;",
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
            let mid = x.wrapping_mul(3).wrapping_add(salt) & MASK;
            let (result, mark) = if i > pivot && z & 1 != 0 {
                (z, mid)
            } else {
                let pending = if i < pivot { x ^ y } else { y };
                (pending, mid.wrapping_mul(5).wrapping_add(z) & MASK)
            };
            ((x ^ mid).wrapping_mul(17).wrapping_add(result) & MASK) ^ mark ^ salt
        },
    },
    // The retained adder can alias this iteration's live cell or an older, retired
    // generator's cell. The scaler sees both the generator's writes and the adder's.
    Family {
        name: "yield-cells",
        py: (
            r"def g_counter(s):
    def scale(d):
        nonlocal s
        s = ((s * 17) ^ d) & 2147483647
        return s
    def add(d):
        nonlocal s
        s = (s + d) & 2147483647
        return s
    word = yield scale
    s = (s + word) & 2147483647
    yield add
    s ^= salt
g_keep = None",
            r"g_count_it = g_counter(x)
g_scale = next(g_count_it)
v = g_scale(y)
g_add = g_count_it.send(z)
if i < pivot or (i > pivot and z & 1):
    g_keep = g_add
v = (v * 5 + g_keep(x ^ i)) & 2147483647
if next(g_count_it, None) is None:
    v ^= g_scale(salt)",
        ),
        ts: (
            r"function* g_counter(s: number): Generator<(d: number) => number, void, number> {
  function scale(d: number) {
    s = ((s * 17) ^ d) & 2147483647;
    return s;
  }
  function add(d: number) {
    s = (s + d) & 2147483647;
    return s;
  }
  const word = yield scale;
  s = (s + word) & 2147483647;
  yield add;
  s ^= salt;
}
let g_keep: ((d: number) => number) | undefined;",
            r"const g_count_it = g_counter(x);
const g_scale = g_count_it.next();
if (g_scale.done) throw new Error('missing scaler');
v = g_scale.value(y);
const g_add = g_count_it.next(z);
if (g_add.done) throw new Error('missing adder');
if (!g_keep || i < pivot || (i > pivot && (z & 1))) g_keep = g_add.value;
v = (v * 5 + g_keep(x ^ i)) & 2147483647;
if (g_count_it.next().done) v ^= g_scale.value(salt);",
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
            let first = (x.wrapping_mul(17) ^ y) & MASK;
            let live = (first + z) & MASK;
            let replace = i < pivot || (i > pivot && z & 1 != 0);
            let held = if replace { live } else { state[0] };
            let added = (held + (x ^ i)) & MASK;
            let retired = (if replace { added } else { live }) ^ salt;
            let last = (retired.wrapping_mul(17) ^ salt) & MASK;
            state[0] = if replace { last } else { added };
            (first.wrapping_mul(5).wrapping_add(added) & MASK) ^ last
        },
    },
    // Two delegators may both be parked on the very same child. Exactly one
    // receives its return value; the other observes exhaustion, even on first entry.
    Family {
        name: "shared-delegate",
        py: (
            r"def g_shared(n):
    arg = yield n
    n = (n * 7 + (salt if arg is None else arg)) & 2147483647
    last = yield n
    return n ^ last
def g_watch(source, tag):
    reply = yield from source
    yield tag if reply is None else (tag + reply) & 2147483647",
            r"g_child = g_shared(x)
g_left = g_watch(g_child, salt)
g_right = g_watch(g_child, y)
v = next(g_left)
g_mid = g_left.send(y) if i < pivot else next(g_right)
if i >= pivot and (x ^ i) & 1:
    g_left, g_right = g_right, g_left
v = (v * 5 + g_mid) & 2147483647
v = (v * 5 + g_left.send(z)) & 2147483647
v = (v * 5 + next(g_right)) & 2147483647
if i >= pivot:
    try:
        g_child.throw(KeyError(y))
    except KeyError as g_err:
        v ^= g_err.args[0]
v ^= next(g_child, salt)",
        ),
        ts: (
            r"function* g_shared(n: number): Generator<number, number | undefined, number | undefined> {
  const arg = yield n;
  n = (n * 7 + (arg ?? salt)) & 2147483647;
  const last = yield n;
  return n ^ (last ?? salt);
}
function* g_watch(source: Generator<number, number | undefined, number | undefined>, tag: number): Generator<number, void, number | undefined> {
  const reply = yield* source;
  yield reply === undefined ? tag : (tag + reply) & 2147483647;
}
function g_take(step: IteratorResult<number, void>): number {
  if (step.done) throw new Error('missing delegated yield');
  return step.value;
}",
            r"const g_child = g_shared(x);
let g_left = g_watch(g_child, salt);
let g_right = g_watch(g_child, y);
v = g_take(g_left.next());
const g_mid = g_take(i < pivot ? g_left.next(y) : g_right.next());
if (i >= pivot && ((x ^ i) & 1)) {
  const g_tmp = g_left;
  g_left = g_right;
  g_right = g_tmp;
}
v = (v * 5 + g_mid) & 2147483647;
v = (v * 5 + g_take(g_left.next(z))) & 2147483647;
v = (v * 5 + g_take(g_right.next())) & 2147483647;
if (i >= pivot) {
  try {
    g_child.throw(y);
  } catch (g_err) {
    if (g_err !== y) throw g_err;
    v ^= y;
  }
}
const g_empty = g_child.next();
if (g_empty.done && g_empty.value === undefined) v ^= salt;",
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
            let split = i >= pivot;
            let mid = x.wrapping_mul(7).wrapping_add(if split { salt } else { y }) & MASK;
            let (first, second) = if split && (x ^ i) & 1 != 0 {
                (y, salt)
            } else {
                (salt, y)
            };
            let winner = (first + (mid ^ z)) & MASK;
            let folded = [mid, winner, second]
                .into_iter()
                .fold(x, |v, item| v.wrapping_mul(5).wrapping_add(item) & MASK);
            folded ^ salt ^ if split { y } else { 0 }
        },
    },
];
