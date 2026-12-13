//! Call frames, lookup invalidation and user code reached through implicit calls.

use super::{Family, Input, MASK};

// Keep both incoming arguments live across the call. Depth is at most eight.
const fn fold(a: u32, b: u32, depth: u32) -> u32 {
    if depth == 0 {
        return a ^ b;
    }
    (fold(b, a ^ depth, depth - 1) + (a ^ (b >> depth))) & MASK
}

/// Paired call shapes. Every class, bound method and captured cell is kernel-local.
pub(super) const FAMILIES: &[Family] = &[
    Family {
        name: "arg-bind",
        py: (
            r#"def c_pack(a, /, b=salt, *tail, scale=3, **opts):
    extra = tail[0] + (tail[1] << 5) if tail else 0
    return (a ^ (b * scale) ^ opts.get("bias", 0) ^ extra) & 2147483647"#,
            r#"if i >= pivot:
    v = c_pack(x, y & 65535, *(z, salt), **{"bias": i, "scale": salt})
elif z & 1:
    v = c_pack(x, bias=y, scale=salt)
else:
    v = c_pack(x)"#,
        ),
        ts: (
            r"function c_pack(a: number, b = salt, scale = 3, bias = 0, ...tail: number[]) {
  const extra = tail.length ? tail[0] + (tail[1] << 5) : 0;
  return (a ^ (b * scale) ^ bias ^ extra) & 2147483647;
}",
            r"if (i >= pivot) {
  v = c_pack(x, y & 65535, salt, i, ...[z, salt]);
} else if (z & 1) {
  v = c_pack(x, undefined, salt, y);
} else {
  v = c_pack(x);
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
            if i >= pivot {
                (x ^ ((y & 65535) * salt) ^ i ^ (z + (salt << 5))) & MASK
            } else if z & 1 != 0 {
                x ^ (salt * salt) ^ y
            } else {
                x ^ (salt * 3)
            }
        },
    },
    Family {
        // The inherited lookup must change, but the saved binding must not.
        name: "method-patch",
        py: (
            r"class C_Base:
    def mix(self, n): return n ^ self.bias
class C_Child(C_Base): pass
def c_patch(self, n): return (n + self.bias) & 2147483647
c_obj = C_Child()
c_saved = c_obj.mix",
            r"if i == pivot: C_Base.mix = c_patch
c_obj.bias = y ^ salt
v = (c_obj.mix(x) + c_saved(z)) & 2147483647",
        ),
        ts: (
            r"class C_Base {
  bias = 0;
  mix(n: number) { return n ^ this.bias; }
}
class C_Child extends C_Base {}
function c_patch(this: C_Base, n: number) { return (n + this.bias) & 2147483647; }
const c_obj = new C_Child();
const c_saved = c_obj.mix.bind(c_obj);",
            r"if (i === pivot) C_Base.prototype.mix = c_patch;
c_obj.bias = y ^ salt;
v = (c_obj.mix(x) + c_saved(z)) & 2147483647;",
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
            let bias = y ^ salt;
            let live = if i < pivot {
                x ^ bias
            } else {
                (x + bias) & MASK
            };
            (live + (z ^ bias)) & MASK
        },
    },
    Family {
        // Compound assignment reads before the RHS, which may itself read the property.
        name: "accessor",
        py: (
            r"class C_Cell:
    def __init__(self): self.raw = 0
    @property
    def value(self):
        self.raw = (self.raw + salt) & 2147483647
        return self.raw
    @value.setter
    def value(self, n): self.raw = (n ^ self.raw) & 2147483647
c_cell = C_Cell()",
            r"c_cell.value += (c_cell.value if z & 1 else y) ^ x
v = c_cell.value",
        ),
        ts: (
            r"class C_Cell {
  raw = 0;
  get value() {
    this.raw = (this.raw + salt) & 2147483647;
    return this.raw;
  }
  set value(n: number) { this.raw = (n ^ this.raw) & 2147483647; }
}
const c_cell = new C_Cell();",
            r"c_cell.value += (z & 1 ? c_cell.value : y) ^ x;
v = c_cell.value;",
        ),
        eval: |Input { x, y, z, salt, .. }, state| {
            let get = |raw: &mut u32| {
                *raw = (*raw + salt) & MASK;
                *raw
            };
            let raw = &mut state[0];
            let left = get(raw);
            let right = if z & 1 != 0 { get(raw) } else { y };
            *raw = ((left + (right ^ x)) ^ *raw) & MASK;
            get(raw)
        },
    },
    Family {
        name: "recursive",
        py: (
            r"def c_fold(a, b, depth):
    if depth == 0: return a ^ b
    inner = c_fold(b, a ^ depth, depth - 1)
    return (inner + (a ^ (b >> depth))) & 2147483647",
            "v = c_fold(x, y, 1 + ((z ^ salt) & (3 if i < pivot else 7)))",
        ),
        ts: (
            r"function c_fold(a: number, b: number, depth: number): number {
  if (depth === 0) return a ^ b;
  const inner = c_fold(b, a ^ depth, depth - 1);
  return (inner + (a ^ (b >> depth))) & 2147483647;
}",
            "v = c_fold(x, y, 1 + ((z ^ salt) & (i < pivot ? 3 : 7)));",
        ),
        eval: |Input {
                   x,
                   y,
                   z,
                   i,
                   pivot,
                   salt,
               },
               _| { fold(x, y, 1 + ((z ^ salt) & if i < pivot { 3 } else { 7 })) },
    },
    Family {
        // Short-circuit calls observe writes to the next element, not a snapshot.
        name: "callback-some",
        py: (
            r"def c_some(items, fn):
    return fn(items[0], 0, items) or fn(items[1], 1, items) or fn(items[2], 2, items)
def c_match(n, j, items):
    nonlocal c_seen
    c_seen = ((c_seen << 3) ^ n) & 2147483647
    if j < 2: items[j + 1] ^= c_seen
    return (c_seen & 3) == 0",
            r"c_seen = salt
c_hit = c_some([x, y, z], c_match)
v = c_seen ^ (salt if c_hit else 0)",
        ),
        ts: (
            r"let c_seen = 0;
function c_match(n: number, j: number, items: number[]) {
  c_seen = ((c_seen << 3) ^ n) & 2147483647;
  if (j < 2) items[j + 1] ^= c_seen;
  return (c_seen & 3) === 0;
}",
            r"c_seen = salt;
const c_hit = [x, y, z].some(c_match);
v = c_seen ^ (c_hit ? salt : 0);",
        ),
        eval: |Input { x, y, z, salt, .. }, _| {
            let mut seen = salt;
            let mut carry = 0;
            for item in [x, y, z] {
                seen = ((seen << 3) ^ item ^ carry) & MASK;
                carry = seen;
                if seen & 3 == 0 {
                    return seen ^ salt;
                }
            }
            seen
        },
    },
    Family {
        // Switch from integers to a user hook. The two uses must run it once each, in order.
        name: "numeric-hook",
        py: (
            r"class C_Num:
    def __init__(self): self.total = 0
    def __radd__(self, left):
        self.total = (self.total + self.step) & 2147483647
        return left + self.total
c_num = C_Num()",
            r"c_num.step = (y ^ salt) | 1
c_rhs = c_num.step if i < pivot else c_num
v = ((x + c_rhs) ^ ((z + c_rhs) << 1)) & 2147483647",
        ),
        ts: (
            r"class C_Num {
  total = 0;
  step = 0;
  valueOf() {
    this.total = (this.total + this.step) & 2147483647;
    return this.total;
  }
}
const c_num = new C_Num();",
            r"c_num.step = (y ^ salt) | 1;
const c_rhs = i < pivot ? c_num.step : c_num;
v = ((x + Number(c_rhs)) ^ ((z + Number(c_rhs)) << 1)) & 2147483647;",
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
            let step = (y ^ salt) | 1;
            let mut convert = || {
                if i < pivot {
                    return step;
                }
                state[0] = (state[0] + step) & MASK;
                state[0]
            };
            ((x + convert()) ^ ((z + convert()) << 1)) & MASK
        },
    },
    Family {
        // Both receivers use the same post. Its super call must still dispatch fee on the leaf.
        name: "super-dispatch",
        py: (
            r"class C_Account:
    def __init__(self): self.balance = 0
    def fee(self, n): return (self.balance + n) & 2147483647
    def post(self, amount, tax):
        self.balance ^= amount
        self.balance = self.fee(tax)
        return self.balance
class C_Ledger(C_Account):
    def post(self, amount, tax):
        before = self.balance
        return before ^ super().post(amount, tax)
class C_Discount(C_Ledger):
    def fee(self, n): return super().fee(n) ^ (self.balance >> 1)
c_regular = C_Ledger()
c_discount = C_Discount()",
            r"c_account = c_discount if i == pivot or (i > pivot and z & salt) else c_regular
v = c_account.post(x, y)",
        ),
        ts: (
            r"class C_Account {
  balance = 0;
  fee(n: number) { return (this.balance + n) & 2147483647; }
  post(amount: number, tax: number) {
    this.balance ^= amount;
    this.balance = this.fee(tax);
    return this.balance;
  }
}
class C_Ledger extends C_Account {
  post(amount: number, tax: number) {
    const before = this.balance;
    return before ^ super.post(amount, tax);
  }
}
class C_Discount extends C_Ledger {
  fee(n: number) { return super.fee(n) ^ (this.balance >> 1); }
}
const c_regular = new C_Ledger();
const c_discount = new C_Discount();",
            r"const c_account = i === pivot || (i > pivot && (z & salt)) ? c_discount : c_regular;
v = c_account.post(x, y);",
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
            let discount = i == pivot || (i > pivot && z & salt != 0);
            let balance = &mut state[usize::from(discount)];
            let before = *balance;
            let charged = before ^ x;
            *balance = (charged + y) & MASK;
            if discount {
                *balance ^= charged >> 1;
            }
            before ^ *balance
        },
    },
    Family {
        // A fresh binding can escape through one argument and be compared through another.
        // Calling it as an instance field must not rebind it to the relay.
        name: "bound-alias",
        py: (
            r"class C_Port:
    def __init__(self): self.value = 0
    def push(self, n):
        self.value = ((self.value << 1) ^ n) & 2147483647
        return self.value
c_relay = C_Port()
c_ports = [C_Port(), C_Port()]
def c_route(callback, alias, install):
    if install: c_relay.push = callback
    return salt if c_relay.push is alias else 0",
            r"c_port = c_ports[(z ^ salt) & 1]
c_push = c_port.push
c_tag = c_route(c_push, c_push, i == pivot or (i > pivot and z & 2))
v = ((c_push(x) ^ c_tag) + c_relay.push(y)) & 2147483647",
        ),
        ts: (
            r"class C_Port {
  value = 0;
  push(n: number) {
    this.value = ((this.value << 1) ^ n) & 2147483647;
    return this.value;
  }
}
const c_relay = new C_Port();
const c_ports = [new C_Port(), new C_Port()];
function c_route(callback: (n: number) => number, alias: (n: number) => number, install: boolean) {
  if (install) c_relay.push = callback;
  return c_relay.push === alias ? salt : 0;
}",
            r"const c_port = c_ports[(z ^ salt) & 1];
const c_push = c_port.push.bind(c_port);
const c_tag = c_route(c_push, c_push, i === pivot || (i > pivot && (z & 2) !== 0));
v = ((c_push(x) ^ c_tag) + c_relay.push(y)) & 2147483647;",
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
            // Slot 3 routes the second write to the relay (0) or a port (1, 2).
            let port = 1 + ((z ^ salt) & 1);
            let install = i == pivot || (i > pivot && z & 2 != 0);
            if install {
                state[3] = port;
            }
            let relay = state[3] as usize;
            let mut push = |index: usize, n| {
                state[index] = ((state[index] << 1) ^ n) & MASK;
                state[index]
            };
            let first = push(port as usize, x) ^ if install { salt } else { 0 };
            (first + push(relay, y)) & MASK
        },
    },
    Family {
        // A different constructor returns an existing base instance. Python must skip
        // __init__ on that result; JS must discard the freshly initialized receiver.
        name: "constructor-return",
        py: (
            r"class C_Packet:
    def __init__(self, n): self.value = n
c_keep = C_Packet(0)
class C_Recycle(C_Packet):
    def __new__(cls, n):
        c_keep.value ^= n
        return c_keep",
            r"c_make = C_Recycle if i == pivot or (i > pivot and z & 1) else C_Packet
c_packet = c_make(x)
c_packet.value = (c_packet.value + y) & 2147483647
v = c_packet.value ^ (c_keep.value >> 1) ^ (salt if c_packet is c_keep else 0)
if z & 2: c_keep = c_packet",
        ),
        ts: (
            r"class C_Packet {
  value: number;
  constructor(n: number) { this.value = n; }
}
let c_keep = new C_Packet(0);
class C_Recycle extends C_Packet {
  constructor(n: number) {
    super(n);
    c_keep.value ^= this.value;
    return c_keep;
  }
}",
            r"const c_make = i === pivot || (i > pivot && (z & 1)) ? C_Recycle : C_Packet;
const c_packet = new c_make(x);
c_packet.value = (c_packet.value + y) & 2147483647;
v = c_packet.value ^ (c_keep.value >> 1) ^ (c_packet === c_keep ? salt : 0);
if (z & 2) c_keep = c_packet;",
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
            let reuse = i == pivot || (i > pivot && z & 1 != 0);
            let initial = if reuse { state[0] ^ x } else { x };
            let value = (initial + y) & MASK;
            let kept = if reuse { value } else { state[0] };
            if reuse || z & 2 != 0 {
                state[0] = value;
            }
            value ^ (kept >> 1) ^ if reuse { salt } else { 0 }
        },
    },
    Family {
        // The middle argument calls the pending method again and can swap the receiver
        // cell. Only the last argument should read from the newly selected lane.
        name: "argument-reentry",
        py: (
            r"class C_Lane:
    def __init__(self): self.value = 0
    def mix(self, a, b, c):
        self.value = (((self.value ^ a) + b) ^ (c >> 1)) & 2147483647
        return self.value
c_left = C_Lane()
c_right = C_Lane()
c_lane = c_left
def c_turn(n, swap):
    nonlocal c_lane
    inner = c_lane.mix(n, salt, c_lane.value)
    if swap: c_lane = c_right if c_lane is c_left else c_left
    return inner",
            r"c_swap = i == pivot or (i > pivot and (z ^ salt) & 4)
v = c_lane.mix(c_lane.value ^ x, c_turn(y, c_swap), c_lane.value ^ z)
v ^= c_lane.value >> 2",
        ),
        ts: (
            r"class C_Lane {
  value = 0;
  mix(a: number, b: number, c: number) {
    this.value = (((this.value ^ a) + b) ^ (c >> 1)) & 2147483647;
    return this.value;
  }
}
const c_left = new C_Lane();
const c_right = new C_Lane();
let c_lane = c_left;
function c_turn(n: number, swap: boolean) {
  const inner = c_lane.mix(n, salt, c_lane.value);
  if (swap) c_lane = c_lane === c_left ? c_right : c_left;
  return inner;
}",
            r"const c_swap = i === pivot || (i > pivot && ((z ^ salt) & 4) !== 0);
v = c_lane.mix(c_lane.value ^ x, c_turn(y, c_swap), c_lane.value ^ z);
v ^= c_lane.value >> 2;",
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
            let receiver = state[2] as usize;
            let old = state[receiver];
            let inner = (((old ^ y) + salt) ^ (old >> 1)) & MASK;
            state[receiver] = inner;
            if i == pivot || (i > pivot && (z ^ salt) & 4 != 0) {
                state[2] ^= 1;
            }
            let current = state[2] as usize;
            let tail = state[current] ^ z;
            state[receiver] = (((inner ^ old ^ x) + inner) ^ (tail >> 1)) & MASK;
            state[receiver] ^ (state[current] >> 2)
        },
    },
    Family {
        // The descriptor runs before either argument. A rejected argument keeps its
        // finally write but cancels the rest of the call window.
        name: "descriptor-unwind",
        py: (
            r"class C_Submit:
    def __get__(self, obj, owner):
        obj.total = ((obj.total << 1) ^ salt) & 2147483647
        return obj.commit
class C_Journal:
    def __init__(self): self.total = 0
    def stage(self, n, reject):
        self.total ^= n
        try:
            if reject: raise ValueError(self.total)
            return self.total
        finally:
            self.total = (self.total + salt) & 2147483647
    def commit(self, a, b):
        self.total = ((self.total + a) ^ (b >> 1)) & 2147483647
        return self.total
    submit = commit
c_journal = C_Journal()",
            r"if i == pivot: C_Journal.submit = C_Submit()
c_stop = 1 + (z & 1) if i > pivot and (i - pivot) & 1 else 0
try:
    v = c_journal.submit(c_journal.stage(x, c_stop == 1), c_journal.stage(y, c_stop == 2))
except ValueError as c_error:
    v = c_error.args[0] ^ z
v ^= c_journal.total >> 2",
        ),
        ts: (
            r"class C_Journal {
  total = 0;
  stage(n: number, reject: boolean) {
    this.total ^= n;
    try {
      if (reject) throw this.total;
      return this.total;
    } finally {
      this.total = (this.total + salt) & 2147483647;
    }
  }
  commit(a: number, b: number) {
    this.total = ((this.total + a) ^ (b >> 1)) & 2147483647;
    return this.total;
  }
  submit(a: number, b: number) { return this.commit(a, b); }
}
const c_journal = new C_Journal();",
            r"if (i === pivot) {
  Object.defineProperty(c_journal, 'submit', {
    get() {
      c_journal.total = ((c_journal.total << 1) ^ salt) & 2147483647;
      return c_journal.commit;
    }
  });
}
const c_stop = i > pivot && ((i - pivot) & 1) ? 1 + (z & 1) : 0;
try {
  v = c_journal.submit(c_journal.stage(x, c_stop === 1), c_journal.stage(y, c_stop === 2));
} catch (c_error) {
  if (typeof c_error !== 'number') throw c_error;
  v = c_error ^ z;
}
v ^= c_journal.total >> 2;",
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
            if i >= pivot {
                state[0] = ((state[0] << 1) ^ salt) & MASK;
            }
            let reject = i > pivot && (i - pivot) & 1 != 0;
            let mut stage = |n| {
                let saved = state[0] ^ n;
                state[0] = (saved + salt) & MASK;
                saved
            };
            let first = stage(x);
            let observed = if reject && z & 1 == 0 {
                first ^ z
            } else {
                let second = stage(y);
                if reject {
                    second ^ z
                } else {
                    state[0] = ((state[0] + first) ^ (second >> 1)) & MASK;
                    state[0]
                }
            };
            observed ^ (state[0] >> 2)
        },
    },
];
