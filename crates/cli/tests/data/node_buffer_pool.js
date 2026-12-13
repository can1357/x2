// RUN: --jit=off --baseline=off %s
// RUN: --jit=off --baseline=always %s
// RUN: --jit=on --jit-hotloop=4 %s
// STDOUT-FILE: node_buffer_pool.out
// Node 26's Buffer pool: which calls cut their buffer from the shared pool, where in it
// (offsets relative to the pool's first buffer, as the pool's own start depends on an
// address), how big the pool's ArrayBuffer is, when a new pool is made (including the room
// a string reserves), aligned allocations, and that the pool cannot be transferred. The
// expected output is node's.

const head = Buffer.allocUnsafe(8);
console.log("first pool", Buffer.poolSize, head.buffer.byteLength, head.buffer === Buffer.allocUnsafe(8).buffer);

Buffer.poolSize = 1024;
const extra = () => Buffer.poolSize + 64;
let anchor;

// Fills the current pool until a new one starts; `anchor` is its first buffer (511 bytes),
// then one probe byte at 512, so the next buffer starts 520 past the anchor, with 504 bytes
// left.
function fresh() {
  for (;;) {
    const b = Buffer.allocUnsafe(511);
    if (b.buffer.byteLength === extra() && b.buffer !== anchor?.buffer) {
      const next = Buffer.allocUnsafe(1);
      if (next.buffer === b.buffer && next.byteOffset - b.byteOffset === 512) {
        anchor = b;
        return;
      }
    }
  }
}

const hex = (b) => Array.from(b, (x) => x.toString(16).padStart(2, "0")).join("");

// `bytes`: whether the contents are defined (allocUnsafe's are not).
function where(label, b, bytes = true) {
  const pooled = b.buffer === anchor.buffer;
  const place = pooled
    ? `pool +${b.byteOffset - anchor.byteOffset}`
    : b.buffer.byteLength === extra()
      ? "new pool"
      : `own ${b.buffer.byteLength} @${b.byteOffset}`;
  console.log(label.padEnd(30), b.length, place, bytes ? hex(b.subarray(0, 8)) : "");
}

function each(label, make, bytes = true) {
  fresh();
  let b;
  try {
    b = make();
  } catch (error) {
    console.log(label.padEnd(30), "throws", error.name, error.code);
    return;
  }
  where(label, b, bytes);
}

each("allocUnsafe(1)", () => Buffer.allocUnsafe(1), false);
each("allocUnsafe(0)", () => Buffer.allocUnsafe(0), false);
each("allocUnsafe(504)", () => Buffer.allocUnsafe(504), false);
each("allocUnsafe(505)", () => Buffer.allocUnsafe(505), false);
each("allocUnsafe(512)", () => Buffer.allocUnsafe(512), false);
each("alloc(5)", () => Buffer.alloc(5));
each("alloc(5, 1)", () => Buffer.alloc(5, 1));
each("allocUnsafeSlow(5)", () => Buffer.allocUnsafeSlow(5), false);
each("of(1, 2)", () => Buffer.of(1, 2));
each("Buffer(3)", () => Buffer(3));
each("from('')", () => Buffer.from(""));
each("from('abc')", () => Buffer.from("abc"));
each("from('abc', 'latin1')", () => Buffer.from("abc", "latin1"));
each("from('6162', 'hex')", () => Buffer.from("6162", "hex"));
each("from('zz', 'hex')", () => Buffer.from("zz", "hex"));
each("from('YWI=', 'base64')", () => Buffer.from("YWI=", "base64"));
each("from('ab', 'utf16le')", () => Buffer.from("ab", "utf16le"));
each("from('é' x 100)", () => Buffer.from("é".repeat(100)));
each("from('a' x 125)", () => Buffer.from("a".repeat(125)));
each("from('a' x 126)", () => Buffer.from("a".repeat(126)));
each("from('a' x 128)", () => Buffer.from("a".repeat(128)));
each("from('a' x 511)", () => Buffer.from("a".repeat(511)));
each("from('a' x 512)", () => Buffer.from("a".repeat(512)));
each("from('é' x 300)", () => Buffer.from("é".repeat(300)));
each("from(hex x 600)", () => Buffer.from("ab".repeat(299) + "zz", "hex"));
each("from([1, 2, 3])", () => Buffer.from([1, 2, 3]));
each("from([])", () => Buffer.from([]));
each("from(Uint16Array)", () => Buffer.from(new Uint16Array([1, 258])));
each("from(Buffer)", () => Buffer.from(Buffer.from("xyz")));
each("from(array-like)", () => Buffer.from({ length: 2, 0: 7, 1: 8 }));
each("from(length NaN)", () => Buffer.from({ length: NaN }));
each("from(length '2')", () => Buffer.from({ length: "2" }));
each("from(toJSON)", () => Buffer.from({ type: "Buffer", data: [9, 10] }));
each("from(String object)", () => Buffer.from(new String("xy")));
each("from(toPrimitive)", () => Buffer.from({ [Symbol.toPrimitive]: () => "pq" }));
each("from(ArrayBuffer)", () => Buffer.from(new ArrayBuffer(4)));
each("from(ArrayBuffer, 1, 2)", () => Buffer.from(new ArrayBuffer(4), 1, 2));
each("from(ArrayBuffer, 5)", () => Buffer.from(new ArrayBuffer(4), 5));
each("from(Uint8Array(600))", () => Buffer.from(new Uint8Array(600)));
each("from(Set)", () => Buffer.from(new Set([1])));
each("from(7)", () => Buffer.from(7));
each("concat 2", () => Buffer.concat([Buffer.from("ab"), Buffer.from("cd")]));
each("concat []", () => Buffer.concat([]));
each("concat total 0", () => Buffer.concat([Buffer.from("ab")], 0));
each("concat total 10", () => Buffer.concat([Buffer.from("ab")], 10));
each("concat 600", () => Buffer.concat([Buffer.alloc(300, 1), Buffer.alloc(300, 2)]));
each("copyBytesFrom", () => Buffer.copyBytesFrom(new Uint16Array([1, 2, 3]), 1, 1));
each("copyBytesFrom empty", () => Buffer.copyBytesFrom(new Uint16Array([1, 2, 3]), 3));
each("copyBytesFrom DataView", () => Buffer.copyBytesFrom(new DataView(new ArrayBuffer(2))));

// Consecutive buffers: 8-byte aligned, one after the other.
fresh();
const a = Buffer.allocUnsafe(3);
const b = Buffer.from("defgh");
const c = Buffer.from([1]);
where("a", a, false);
where("b", b);
where("c", c);

// The room a string reserves is 4 bytes a unit while that is under the threshold: after one
// 8-byte buffer 496 bytes are left, which 124 units fit and 125 (reserving 500) do not.
fresh();
Buffer.allocUnsafe(8);
where("from('a' x 124) after 8", Buffer.from("a".repeat(124)));
fresh();
Buffer.allocUnsafe(8);
where("from('a' x 125) after 8", Buffer.from("a".repeat(125)));

// Aligned allocations.
fresh();
Buffer.allocUnsafe(8);
where("allocUnsafe(8, 64)", Buffer.allocUnsafe(8, 64), false);
fresh();
where("allocUnsafe(8, 8)", Buffer.allocUnsafe(8, 8), false);
const big = Buffer.allocUnsafe(8, 128);
console.log("allocUnsafe(8, 128)", big.length, big.buffer.byteLength, big.byteOffset < 128);
const slow = Buffer.allocUnsafeSlow(8, 16);
console.log("allocUnsafeSlow(8, 16)", slow.length, slow.buffer.byteLength, slow.byteOffset < 16);
console.log("allocUnsafeSlow(0, 16)", Buffer.allocUnsafeSlow(0, 16).buffer.byteLength);
for (const alignment of [3, 0, 2 ** 31, 1.5, "8"]) {
  try {
    Buffer.allocUnsafe(5, alignment);
    console.log("alignment", alignment, "ok");
  } catch (error) {
    console.log("alignment", alignment, error.name, error.code);
  }
}

// A new pool takes the poolSize read when it is made; the threshold follows poolSize at once.
fresh();
Buffer.poolSize = 2048;
const wide = Buffer.allocUnsafe(700);
console.log("after poolSize 2048", wide.buffer === anchor.buffer, wide.buffer.byteLength);
Buffer.poolSize = 1024;
console.log("after poolSize 1024", Buffer.allocUnsafe(700).buffer.byteLength);

// The pool cannot be transferred, so no pooled buffer is ever detached by another's.
fresh();
const kept = Buffer.from("keep");
try {
  kept.buffer.transfer();
  console.log("transfer ok");
} catch (error) {
  console.log("transfer", error.name);
}
try {
  structuredClone(kept.buffer, { transfer: [kept.buffer] });
  console.log("clone transfer ok");
} catch (error) {
  console.log("clone transfer", error.name);
}
console.log("kept", kept.toString(), kept.length);
