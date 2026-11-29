// RUN: %s

import assert from 'node:assert/strict';
import { gzipSync, gunzipSync, deflateSync, inflateSync } from 'bun';
import { deflateSync as zlibDeflate } from 'node:zlib';

const view = new DataView(Uint8Array.of(0xff, 97, 98, 99, 0xff).buffer, 1, 3);
const raw = deflateSync(view, { windowBits: 31 });
assert.strictEqual(Object.getPrototypeOf(raw), Uint8Array.prototype);
assert.strictEqual(Buffer.from(raw).toString('hex'), '4b4c4a0600');
assert.strictEqual(Buffer.from(inflateSync(raw)).toString(), 'abc');
assert.strictEqual(Buffer.from(inflateSync(zlibDeflate('abc'), { windowBits: 15 })).toString(), 'abc');

const first = gzipSync(view), second = gzipSync('ignored second member');
assert.strictEqual(Buffer.from(gunzipSync(Buffer.concat([first, second]))).toString(), 'abc');
assert.throws(() => gunzipSync(first.subarray(0, first.length - 1)), { message: 'Zlib returned an error' });
assert.throws(() => gzipSync(view, { memLevel: 2.5 }), { name: 'RangeError', code: 'ERR_OUT_OF_RANGE' });
