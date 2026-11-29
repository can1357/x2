// RUN: %tiers %s
// RUN: --jit=on --deopt-stress %s
// STDOUT: numeric bindings ok

function check(ok, message) { if (!ok) throw new Error(message); }
function mix(src, dst) {
    for (let i = 0; i < src.length; i++) dst[i] = Math.imul(src[i], 0x9e3779b1);
}
const original = Math, imul = Math.imul;
const src = new Int32Array(160), dst = new Int32Array(160);
for (let i = 0; i < src.length; ++i) src[i] = i - 83;
for (let j = 0; j < 32; j++) mix(src, dst);
for (let i = 0; i < src.length; i++) check(dst[i] === imul(src[i], 0x9e3779b1), 'native imul');
let calls = 0;
try {
    const replacement = { salt: 17, imul(x, k) { calls++; return this.salt + x; } };
    globalThis.Math = replacement;
    mix(src, dst);
    check(calls === src.length && dst[0] === src[0] + 17, 'replaced global and receiver');
    calls = 0;
    globalThis.Math = Object.create({get imul() { calls++; return imul; }});
    mix(src, dst);
    check(calls === src.length && dst[0] === imul(src[0], 0x9e3779b1), 'inherited getter');
    calls = 0;
    globalThis.Math = Object.defineProperty({}, 'imul', { get() { calls++; return imul; } });
    mix(src, dst);
    check(calls === src.length, 'own getter returning original intrinsic');
} finally { globalThis.Math = original; }
let reads = 0;
Object.defineProperty(src, 'length', { get() { reads++; return 2; } });
dst.fill(42);
mix(src, dst);
check(reads === 3 && dst[1] === imul(src[1], 0x9e3779b1) && dst[2] === 42, 'shadowed length');
console.log('numeric bindings ok');
