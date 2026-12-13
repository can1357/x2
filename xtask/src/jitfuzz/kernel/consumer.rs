//! Native consumers that share cursors, observe live storage or re-enter other consumers.

use super::{Family, Input, MASK};

/// Interactions of standard consumers with live collections, shared cursors and callbacks.
pub(super) const FAMILIES: &[Family] = &[
    Family {
        name: "live-cursor",
        py: (
            "u_line = [0, 0, 0, 0]",
            r"u_line[1] = x & 255
u_line[2] = y & 255
v = 1
for u_pos, u_item in enumerate(u_line):
    v = ((v * 41) ^ u_item) & 2147483647
    if u_pos == 0: u_line.append((u_item ^ u_line[2] ^ z) & 255)
    if u_pos == 1 and i >= pivot: u_line.pop(0)
if i < pivot: u_line.pop(0)",
        ),
        ts: (
            "const u_line = [0, 0, 0, 0];",
            r"u_line[1] = x & 255;
u_line[2] = y & 255;
v = 1;
for (const [u_pos, u_item] of u_line.entries()) {
  v = ((v * 41) ^ u_item) & 2147483647;
  if (u_pos === 0) u_line.push((u_item ^ u_line[2] ^ z) & 255);
  if (u_pos === 1 && i >= pivot) u_line.shift();
}
if (i < pivot) u_line.shift();",
        ),
        eval: |Input {
                   x, y, z, i, pivot, ..
               },
               state| {
            // Only the two ends survive the overwrites. Moving the head early skips c.
            let (a, b, c, d) = (state[0], x & 255, y & 255, state[1]);
            let e = (a ^ c ^ z) & 255;
            state[0] = b;
            state[1] = e;
            let mix = |v: u32, n| (v.wrapping_mul(41) ^ n) & MASK;
            let mut v = mix(mix(1, a), b);
            if i < pivot {
                v = mix(v, c);
            }
            mix(mix(v, d), e)
        },
    },
    Family {
        // Rejection consumes the corresponding ticket, but not the following one.
        name: "all-tickets",
        py: (
            r"u_tag = 0
def u_accept(u_n, u_ticket):
    nonlocal u_tag
    u_tag = (u_tag * 17 + (u_n ^ u_ticket)) & 4095
    return (u_tag & u_stop) == 0",
            r"u_stop = 0 if i < pivot else 1 << (salt & 7)
u_tickets = iter([salt, i, (x ^ y) & 4095, (z ^ u_tag) & 4095])
u_ok = all(map(u_accept, [x, y, z, u_tag], u_tickets))
v = (u_tag << 14) + next(u_tickets, 4096) + (8192 if u_ok else 0)",
        ),
        ts: (
            "let u_tag = 0;",
            r"const u_stop = i < pivot ? 0 : 1 << (salt & 7);
const u_tickets = [salt, i, (x ^ y) & 4095, (z ^ u_tag) & 4095].values();
const u_ok = [x, y, z, u_tag].every(u_n => {
  const u_ticket = u_tickets.next();
  if (u_ticket.done) return false;
  u_tag = (u_tag * 17 + (u_n ^ u_ticket.value)) & 4095;
  return (u_tag & u_stop) === 0;
});
const u_rest = u_tickets.next();
v = (u_tag << 14) + (u_rest.done ? 4096 : u_rest.value) + (u_ok ? 8192 : 0);",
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
            let stop = if i < pivot { 0 } else { 1 << (salt & 7) };
            let tickets = [salt, i, (x ^ y) & 4095, (z ^ state[0]) & 4095];
            for (j, n) in [x, y, z, state[0]].into_iter().enumerate() {
                state[0] = (state[0] * 17 + (n ^ tickets[j])) & 4095;
                if state[0] & stop != 0 {
                    return (state[0] << 14) + tickets.get(j + 1).copied().unwrap_or(4096);
                }
            }
            (state[0] << 14) + 4096 + 8192
        },
    },
    Family {
        name: "zip-tail",
        py: (
            "",
            r"u_row = [x & 255, y & 255, z & 255, i, salt, (x ^ z) & 255, (y ^ i) & 255]
u_it = iter(u_row)
u_left = 4 if i < pivot else 1 + (x & 1)
v = 1
for u_a, u_b in zip(u_it, u_it):
    v = ((v * 31) ^ (u_a << 8) ^ u_b) & 2147483647
    u_left -= 1
    if u_left == 0: break
u_tail = list(u_it)
u_row.append(salt)
v ^= len(u_tail) << 19
for u_extra in u_tail:
    v = ((v * 17) ^ u_extra) & 2147483647
v ^= next(u_it, 256) << 12",
        ),
        ts: (
            "",
            r"const u_row = [x & 255, y & 255, z & 255, i, salt, (x ^ z) & 255, (y ^ i) & 255];
const u_it = u_row.values();
let u_left = i < pivot ? 4 : 1 + (x & 1);
v = 1;
for (const u_a of u_it) {
  const u_b = u_it.next();
  if (u_b.done) break;
  v = ((v * 31) ^ (u_a << 8) ^ u_b.value) & 2147483647;
  if (--u_left === 0) break;
}
const u_tail = [...u_it];
u_row.push(salt);
v ^= u_tail.length << 19;
for (const u_extra of u_tail) {
  v = ((v * 17) ^ u_extra) & 2147483647;
}
v ^= (u_it.next().done ? 256 : salt) << 12;",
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
            let row = [
                x & 255,
                y & 255,
                z & 255,
                i,
                salt,
                (x ^ z) & 255,
                (y ^ i) & 255,
            ];
            // A failed final pair consumes the odd element. A break leaves the tail intact.
            let consumed = if i < pivot {
                7
            } else {
                2 + 2 * (x & 1) as usize
            };
            let mut v = 1_u32;
            for &[a, b] in row[..consumed].as_chunks::<2>().0 {
                v = (v.wrapping_mul(31) ^ (a << 8) ^ b) & MASK;
            }
            let tail = &row[consumed..];
            v ^= (tail.len() as u32) << 19;
            for &n in tail {
                v = (v.wrapping_mul(17) ^ n) & MASK;
            }
            v ^ (256 << 12)
        },
    },
    Family {
        // Rebind the callback for one nested sort. The outer consumer must keep its
        // original callback; neither the keys nor the nested effect depend on call order.
        name: "reentrant-sort",
        py: (
            r"def u_backward(u_n):
    return -(u_n & 48)
def u_forward(u_n):
    nonlocal u_order, u_inside
    if u_active and u_order is u_forward:
        u_order = u_backward
        u_inside = sorted(u_rows, key=u_order)[salt & 3]
    return u_n & 12",
            r"u_rows = [x & 252, (y & 252) | 1, (z & 252) | 2, (i & 252) | 3]
u_active = i >= pivot
u_order = u_forward
u_inside = salt
u_sorted = sorted(u_rows, key=u_order)
v = u_inside
for u_n in u_sorted:
    v = ((v * 131) ^ u_n) & 2147483647",
        ),
        ts: (
            r"let u_rows: number[];
let u_active: boolean, u_inside: number;
function u_backward(u_a: number, u_b: number) {
  return (u_b & 48) - (u_a & 48);
}
function u_forward(u_a: number, u_b: number): number {
  if (u_active && u_order === u_forward) {
    u_order = u_backward;
    u_inside = u_rows.slice().sort(u_order)[salt & 3];
  }
  return (u_a & 12) - (u_b & 12);
}
let u_order = u_forward;",
            r"u_rows = [x & 252, (y & 252) | 1, (z & 252) | 2, (i & 252) | 3];
u_active = i >= pivot;
u_order = u_forward;
u_inside = salt;
const u_sorted = u_rows.slice().sort(u_order);
v = u_inside;
for (const u_n of u_sorted) {
  v = ((v * 131) ^ u_n) & 2147483647;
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
            // Low bits tag insertion order even when every key ties.
            let mut rows = [x & 0xfc, (y & 0xfc) | 1, (z & 0xfc) | 2, (i & 0xfc) | 3];
            let v = if i >= pivot {
                let mut nested = rows;
                nested.sort_by_key(|n| 0x30 - (n & 0x30));
                nested[(salt & 3) as usize]
            } else {
                salt
            };
            rows.sort_by_key(|n| n & 0x0c);
            rows.into_iter()
                .fold(v, |v, n| (v.wrapping_mul(131) ^ n) & MASK)
        },
    },
    Family {
        // Each inner input captures the carry once, before mapping any of its elements.
        name: "nested-flat",
        py: (
            r"u_carry = 0
def u_emit(u_head, u_tail):
    nonlocal u_carry
    u_carry = (u_carry * 7 + (u_head & 255) + u_tail) & 255
    return u_carry",
            r"u_parts = [u_emit(u_head, u_tail)
    for u_head in (x, y, z)
    for u_tail in (u_head & 15, salt, u_carry)
    if i < pivot or (u_head ^ u_tail) & 3]
v = salt
for u_part in u_parts:
    v = ((v * 37) ^ u_part) & 2147483647
v ^= u_carry << 22",
        ),
        ts: (
            r"let u_carry = 0;
function u_emit(u_head: number, u_tail: number) {
  u_carry = (u_carry * 7 + (u_head & 255) + u_tail) & 255;
  return u_carry;
}",
            r"const u_parts = [x, y, z].flatMap(u_head =>
  [u_head & 15, salt, u_carry]
    .filter(u_tail => i < pivot || ((u_head ^ u_tail) & 3) !== 0)
    .map(u_tail => u_emit(u_head, u_tail)));
v = u_parts.reduce((u_acc, u_part) => ((u_acc * 37) ^ u_part) & 2147483647, salt);
v ^= u_carry << 22;",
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
            let mut v = salt;
            for head in [x, y, z] {
                for tail in [head & 15, salt, state[0]] {
                    if i < pivot || (head ^ tail) & 3 != 0 {
                        state[0] = (state[0] * 7 + (head & 255) + tail) & 255;
                        v = (v.wrapping_mul(37) ^ state[0]) & MASK;
                    }
                }
            }
            v ^ (state[0] << 22)
        },
    },
];
