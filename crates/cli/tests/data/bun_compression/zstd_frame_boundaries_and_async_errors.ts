// RUN: %s

import assert from 'node:assert/strict';
import * as builtins from 'py:builtins';
import { zstdCompress, zstdCompressSync, zstdDecompress, zstdDecompressSync } from 'bun';

// The codec is optional on hosts without libzstd; use the existing native module as the probe.
let available = false;
try { builtins.__import__('_zstd'); available = true; } catch (error) {
    if (error.name !== 'ModuleNotFoundError') throw error;
}
if (available) {
    assert.throws(() => zstdCompress('abc', { level: 0 }), { code: 'ERR_INVALID_ARG_TYPE' });
    const a = zstdCompressSync('abc');
    assert.strictEqual(a.toString('hex'), '28b52ffd2003190000616263');
    const job = zstdCompress(Buffer.from('def'));
    let settled = false;
    const result = job.then((value) => { settled = true; return value; });
    await Promise.resolve();
    assert.strictEqual(settled, false);
    const both = zstdDecompressSync(Buffer.concat([a, await result]));
    assert.strictEqual(Buffer.isBuffer(both), true);
    assert.strictEqual(both.toString(), 'abcdef');

    const truncated = a.subarray(0, a.length - 1);
    const error = { code: 'ERR_ZSTD', message: 'Decompression failed: InvalidZstdData' };
    assert.throws(() => zstdDecompressSync(truncated), error);
    await assert.rejects(zstdDecompress(truncated), error);
}
