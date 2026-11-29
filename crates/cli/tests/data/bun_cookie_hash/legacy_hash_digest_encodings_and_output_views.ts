// RUN: %s

import { SHA1, sha } from 'bun';
import { Buffer } from 'node:buffer';
import assert from 'node:assert/strict';

for (const [hash, hex] of [
    [SHA1.hash, 'a9993e364706816aba3e25717850c26c9cd0d89d'],
    [sha, '53048e2681941ef99b2e29b76b4c7dabe4c2d0c634fc6d46e0e2f13107e7af23'],
]) {
    const expected = Buffer.from(hex, 'hex');
    for (const encoding of ['hex', 'base64', 'base64url', 'utf8', 'utf16le', 'ucs2', 'ascii', 'latin1', 'binary']) {
        assert.equal(hash('abc', encoding), expected.toString(encoding), encoding);
    }
    const raw = hash(new Blob(['abc']));
    assert.equal(raw.constructor, Uint8Array);
    assert.equal(Buffer.from(raw).toString('hex'), hex);
    assert.equal(hash('abc', 'BUFFER').constructor, Buffer);

    const bytes = new Uint8Array(expected.length + 8).fill(0xff);
    const view = new DataView(bytes.buffer, 4, expected.length);
    assert.equal(hash('abc', view), view);
    assert.equal(Buffer.from(bytes.subarray(4, -4)).toString('hex'), hex);
    assert.equal(bytes[3], 0xff);
    assert.equal(bytes[bytes.length - 4], 0xff);
    assert.throws(() => hash('abc', new Uint8Array(expected.length - 1)), { code: 'ERR_INVALID_ARG_TYPE' });
}

const h = new SHA1().update('a').update(new Uint8Array([98, 99]));
assert.throws(() => h.digest('unknown'), { code: 'ERR_INVALID_ARG_VALUE' });
assert.throws(() => h.digest(new Uint8Array(19)), { code: 'ERR_INVALID_ARG_TYPE' });
assert.equal(h.digest('hex'), 'a9993e364706816aba3e25717850c26c9cd0d89d');
assert.throws(() => h.digest(), { code: 'ERR_INVALID_STATE' });
