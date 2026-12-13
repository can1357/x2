//! Awaited values and failures. Python suspends in `__await__` and a small driver echoes the
//! yielded value; JavaScript suspends at a promise and resumes in the job queue.

use super::{Family, Input, MASK};

/// Both closures capture the same initial total before either commits. A thenable adds
/// one job ahead of the left continuation, letting the right one finish first.
const fn paired(input: Input, state: &mut [u32; 8]) -> u32 {
    const fn commit(total: &mut u32, frame: &mut u32, value: u32) -> u32 {
        *frame = frame.wrapping_mul(3).wrapping_add(value) & MASK;
        *total = total.wrapping_mul(5).wrapping_add(*frame) & MASK;
        *frame ^ *total
    }

    let Input {
        x,
        y,
        z,
        i,
        pivot,
        salt,
    } = input;
    let [total, ..] = state;
    let mut left = x ^ *total;
    let mut right = y ^ *total;
    let a = commit(total, &mut left, x ^ salt);
    let b = commit(total, &mut right, y ^ salt);
    let (first, second) = if i == pivot || (i > pivot && z & 1 != 0) {
        let second = commit(total, &mut right, b);
        (commit(total, &mut left, a ^ salt), second)
    } else {
        (commit(total, &mut left, a), commit(total, &mut right, b))
    };
    (first.wrapping_mul(13).wrapping_add(second) & MASK) ^ *total
}

/// The kernel emitter wraps these families in an async function, awaited in source order.
pub(super) const FAMILIES: &[Family] = &[
    Family {
        name: "await",
        py: (
            r"async def a_read(value, fail):
    n = await A_Pause(value)
    if fail: raise ValueError(n)
    return n ^ salt",
            r"try:
    v = await a_read(x, i == pivot or (i > pivot and y & 1))
except ValueError as a_err:
    v = await A_Pause(a_err.args[0] ^ z)
finally:
    v = (v + i) & 2147483647",
        ),
        ts: (
            r"async function a_read(value: number, fail: boolean) {
  const n = await Promise.resolve(value);
  if (fail) throw n;
  return n ^ salt;
}",
            r"try {
  v = await a_read(x, i === pivot || (i > pivot && (y & 1) !== 0));
} catch (a_err) {
  v = await Promise.resolve(Number(a_err) ^ z);
} finally {
  v = (v + i) & 2147483647;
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
            let fail = i == pivot || (i > pivot && y & 1 != 0);
            ((x ^ if fail { z } else { salt }) + i) & MASK
        },
    },
    Family {
        name: "async-send",
        py: (
            r"a_seen = 0
async def a_channel(n):
    nonlocal a_seen
    try:
        sent = yield await A_Pause(n)
        yield await A_Pause(sent ^ salt)
        a_seen = 1
    finally:
        a_seen = a_seen * 3 + 2",
            r"a_seen = 0
a_it = a_channel(x)
v = await a_it.__anext__()
v = (v + await a_it.asend(y)) & 2147483647
if i < pivot:
    v ^= await anext(a_it, z)
else:
    await a_it.aclose()
v ^= a_seen",
        ),
        ts: (
            r"let a_seen = 0;
async function* a_channel(n: number): AsyncGenerator<number, void, number> {
  try {
    const sent = yield await Promise.resolve(n);
    yield await Promise.resolve(sent ^ salt);
    a_seen = 1;
  } finally {
    a_seen = a_seen * 3 + 2;
  }
}",
            r"a_seen = 0;
const a_it = a_channel(x);
const a_first = await a_it.next();
const a_second = await a_it.next(y);
if (a_first.done || a_second.done) throw new Error('early completion');
v = (a_first.value + a_second.value) & 2147483647;
if (i < pivot) {
  if ((await a_it.next()).done) v ^= z;
} else {
  await a_it.return();
}
v ^= a_seen;",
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
            let payload = (x + (y ^ salt)) & MASK;
            payload ^ if i < pivot { z ^ 5 } else { 2 }
        },
    },
    Family {
        name: "async-iter",
        py: (
            r"a_closed = 0
async def a_range(n):
    nonlocal a_closed
    try:
        for j in range(4):
            yield await A_Pause(n ^ j)
    finally:
        a_closed = await A_Pause(j + salt)",
            r"a_closed = 0
a_stream = a_range(x)
v = 0
async for a_value in a_stream:
    v = (v * 13 + a_value) & 2147483647
    if i >= pivot and (a_value ^ x) == (z & 3): break
await a_stream.aclose()
v ^= a_closed",
        ),
        ts: (
            r"let a_closed = 0;
async function* a_range(n: number) {
  let j = 0;
  try {
    for (j = 0; j < 4; j++) yield await Promise.resolve(n ^ j);
  } finally {
    a_closed = await Promise.resolve(Math.min(j, 3) + salt);
  }
}",
            r"a_closed = 0;
v = 0;
for await (const a_value of a_range(x)) {
  v = (v * 13 + a_value) & 2147483647;
  if (i >= pivot && (a_value ^ x) === (z & 3)) break;
}
v ^= a_closed;",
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
            let last = if i < pivot { 3 } else { z & 3 };
            let v = (0..=last).fold(0_u32, |v, j| v.wrapping_mul(13).wrapping_add(x ^ j) & MASK);
            v ^ (last + salt)
        },
    },
    Family {
        name: "async-throw",
        py: (
            r"a_trace = 0
async def a_reply(n):
    nonlocal a_trace
    try:
        try:
            sent = yield n
            n ^= sent
        except KeyError as exc:
            n = await A_Pause((n + exc.args[0]) & 2147483647)
        yield n ^ a_trace
    finally:
        a_trace = await A_Pause((a_trace * 5 + n + salt) & 2147483647)",
            r"a_it = a_reply(x)
a_first = await a_it.__anext__()
if i == pivot or (i > pivot and z & 1):
    a_second = await a_it.athrow(KeyError(y))
else:
    a_second = await a_it.asend(y)
v = (a_first * 13 + a_second) & 2147483647
if i > pivot and z & 2:
    try:
        await a_it.athrow(ValueError(z))
    except ValueError as a_err:
        v ^= a_err.args[0]
else:
    await a_it.aclose()
v ^= a_trace",
        ),
        ts: (
            r"let a_trace = 0;
async function* a_reply(n: number): AsyncGenerator<number, void, number> {
  try {
    try {
      const sent = yield n;
      n ^= sent;
    } catch (exc) {
      if (typeof exc !== 'number') throw exc;
      n = await Promise.resolve((n + exc) & 2147483647);
    }
    yield n ^ a_trace;
  } finally {
    a_trace = await Promise.resolve((a_trace * 5 + n + salt) & 2147483647);
  }
}",
            r"const a_it = a_reply(x);
const a_first = await a_it.next();
const a_second = i === pivot || (i > pivot && (z & 1))
  ? await a_it.throw(y) : await a_it.next(y);
if (a_first.done || a_second.done) throw new Error('early completion');
v = (a_first.value * 13 + a_second.value) & 2147483647;
if (i > pivot && (z & 2)) {
  try {
    await a_it.throw(z);
  } catch (a_err) {
    if (typeof a_err !== 'number') throw a_err;
    v ^= a_err;
  }
} else {
  await a_it.return();
}
v ^= a_trace;",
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
            let n = if i == pivot || (i > pivot && z & 1 != 0) {
                (x + y) & MASK
            } else {
                x ^ y
            };
            let [trace, ..] = state;
            let v = x.wrapping_mul(13).wrapping_add(n ^ *trace) & MASK;
            *trace = trace.wrapping_mul(5).wrapping_add(n + salt) & MASK;
            v ^ *trace ^ if i > pivot && z & 2 != 0 { z } else { 0 }
        },
    },
    Family {
        name: "async-scope",
        py: (
            r"a_log = 0
class A_Scope:
    def __init__(self, key, suppress):
        self.key = key
        self.suppress = suppress
    async def __aenter__(self):
        nonlocal a_log
        a_log = await A_Pause((a_log * 3 + self.key) & 2147483647)
        return a_log
    async def __aexit__(self, kind, value, tb):
        nonlocal a_log
        a_log = await A_Pause((a_log * 7 + self.key) & 2147483647)
        return kind is ValueError and self.suppress
async def a_scoped(n, m, mode):
    async with A_Scope(n, False) as left:
        async with A_Scope(m, mode == 1) as right:
            result = await A_Pause((left + right) & 2147483647)
            if mode: raise ValueError(result)
            return result
        return left ^ a_log",
            r"a_mode = 0 if i < pivot else 1 + ((z ^ salt) & 1)
try:
    v = await a_scoped(x, y, a_mode)
except ValueError as a_err:
    v = a_err.args[0] ^ z
v ^= a_log",
        ),
        ts: (
            r"let a_log = 0;
async function a_acquire(key: number) {
  a_log = await Promise.resolve((a_log * 3 + key) & 2147483647);
  return {
    value: a_log,
    async [Symbol.asyncDispose]() {
      a_log = await Promise.resolve((a_log * 7 + key) & 2147483647);
    }
  };
}
async function a_scoped(n: number, m: number, mode: number) {
  await using left = await a_acquire(n);
  try {
    await using right = await a_acquire(m);
    const result = await Promise.resolve((left.value + right.value) & 2147483647);
    if (mode) throw result;
    return result;
  } catch (err) {
    if (typeof err !== 'number' || mode !== 1) throw err;
    return left.value ^ a_log;
  }
}",
            r"const a_mode = i < pivot ? 0 : 1 + ((z ^ salt) & 1);
try {
  v = await a_scoped(x, y, a_mode);
} catch (a_err) {
  if (typeof a_err !== 'number') throw a_err;
  v = a_err ^ z;
}
v ^= a_log;",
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
            let [log, ..] = state;
            let left = log.wrapping_mul(3).wrapping_add(x) & MASK;
            let right = left.wrapping_mul(3).wrapping_add(y) & MASK;
            let result = (left + right) & MASK;
            let inner_exit = right.wrapping_mul(7).wrapping_add(y) & MASK;
            *log = inner_exit.wrapping_mul(7).wrapping_add(x) & MASK;
            let observed = if i < pivot {
                result
            } else if (z ^ salt) & 1 == 0 {
                left ^ inner_exit
            } else {
                result ^ z
            };
            observed ^ *log
        },
    },
    Family {
        name: "async-relay",
        py: (
            r"a_cursor = 0
async def a_chunk(n):
    nonlocal a_cursor
    try:
        for j in range(2):
            n = (n * 5 + a_cursor + j) & 2147483647
            yield await A_Pause(n)
    finally:
        a_cursor = await A_Pause((a_cursor * 11 + n) & 2147483647)
async def a_relay(n):
    nonlocal a_cursor
    try:
        for k in range(2):
            src = a_chunk(n ^ k)
            try:
                async for item in src:
                    yield item
            finally:
                await src.aclose()
        a_cursor ^= n
    finally:
        a_cursor = await A_Pause((a_cursor * 7 + salt) & 2147483647)",
            r"a_remaining = 5 if i < pivot else 1 + (z & 3)
a_stream = a_relay(x)
v = 0
async for a_item in a_stream:
    v = (v * 13 + a_item) & 2147483647
    a_remaining -= 1
    if not a_remaining: break
await a_stream.aclose()
v ^= a_cursor",
        ),
        ts: (
            r"let a_cursor = 0;
async function* a_chunk(n: number) {
  try {
    for (let j = 0; j < 2; j++) {
      n = (n * 5 + a_cursor + j) & 2147483647;
      yield await Promise.resolve(n);
    }
  } finally {
    a_cursor = await Promise.resolve((a_cursor * 11 + n) & 2147483647);
  }
}
async function* a_relay(n: number) {
  try {
    for (let k = 0; k < 2; k++) yield* a_chunk(n ^ k);
    a_cursor ^= n;
  } finally {
    a_cursor = await Promise.resolve((a_cursor * 7 + salt) & 2147483647);
  }
}",
            r"let a_remaining = i < pivot ? 5 : 1 + (z & 3);
v = 0;
for await (const a_item of a_relay(x)) {
  v = (v * 13 + a_item) & 2147483647;
  if (!--a_remaining) break;
}
v ^= a_cursor;",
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
            let [cursor, ..] = state;
            let count = if i < pivot { 4 } else { 1 + (z & 3) };
            let mut v = 0_u32;
            for k in 0..count.div_ceil(2) {
                let mut n = x ^ k;
                for j in 0..(count - 2 * k).min(2) {
                    n = n.wrapping_mul(5).wrapping_add(*cursor + j) & MASK;
                    v = v.wrapping_mul(13).wrapping_add(n) & MASK;
                }
                *cursor = cursor.wrapping_mul(11).wrapping_add(n) & MASK;
            }
            // Breaking on the fourth item closes both frames without exhausting the relay.
            if i < pivot {
                *cursor ^= x;
            }
            *cursor = cursor.wrapping_mul(7).wrapping_add(salt) & MASK;
            v ^ *cursor
        },
    },
    Family {
        name: "await-pair",
        py: (
            r"a_total = 0
async def a_work(n, slow):
    frame = n ^ a_total
    def commit(value):
        nonlocal frame, a_total
        frame = (frame * 3 + value) & 2147483647
        a_total = (a_total * 5 + frame) & 2147483647
        return frame ^ a_total
    token = commit(await A_Pause(n ^ salt))
    if slow: token = await A_Pause(token ^ salt)
    return commit(await A_Pause(token))
class A_Join:
    def __init__(self, left, right):
        self.jobs = [(left, None, 0), (right, None, 1)]
    def __await__(self):
        results = [0, 0]
        for task, reply, index in self.jobs:
            try:
                sent = task.send(reply)
            except StopIteration as end:
                results[index] = end.value
            else:
                reply = yield sent
                self.jobs.append((task, reply, index))
        return results",
            r"a_slow = i == pivot or (i > pivot and z & 1)
a_left, a_right = await A_Join(a_work(x, a_slow), a_work(y, False))
v = ((a_left * 13 + a_right) & 2147483647) ^ a_total",
        ),
        ts: (
            r"let a_total = 0;
async function a_work(n: number, slow: boolean) {
  let frame = n ^ a_total;
  function commit(value: number) {
    frame = (frame * 3 + value) & 2147483647;
    a_total = (a_total * 5 + frame) & 2147483647;
    return frame ^ a_total;
  }
  const token = commit(await Promise.resolve(n ^ salt));
  const next = slow
    ? { then(resolve: (value: number) => void) { resolve(token ^ salt); } }
    : Promise.resolve(token);
  return commit(await next);
}",
            r"const a_slow = i === pivot || (i > pivot && (z & 1) !== 0);
const [a_left, a_right] = await Promise.all([a_work(x, a_slow), a_work(y, false)]);
v = ((a_left * 13 + a_right) & 2147483647) ^ a_total;",
        ),
        eval: paired,
    },
];
