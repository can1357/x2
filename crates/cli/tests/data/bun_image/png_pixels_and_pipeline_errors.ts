// RUN: %s

import assert from 'node:assert/strict';
import { inflateSync } from 'node:zlib';

// RGBA: opaque red, then half-transparent blue.
const fixture = Buffer.from('iVBORw0KGgoAAAANSUhEUgAAAAIAAAABCAYAAAD0In+KAAAADklEQVR4nGP4z8AAQg0AD3oDfnfpf5cAAAAASUVORK5CYII=', 'base64');
const source = new Blob([fixture]);
const pipeline = source.image().rotate(90).flip().resize(1, 2, { filter: 'nearest' }).png({ compressionLevel: 0 });
const { Image } = await import('bun');
assert.deepEqual(await pipeline.metadata(), { width: 2, height: 1, format: 'png' });
const response = new Response(pipeline);
const png = Buffer.from(await response.bytes());
assert.deepEqual([pipeline.width, pipeline.height], [1, 2]);
const idat = [];
for (let offset = 8; offset + 12 <= png.length;) {
    const length = png.readUInt32BE(offset);
    if (png.toString('ascii', offset + 4, offset + 8) === 'IDAT') {
        idat.push(png.subarray(offset + 8, offset + 8 + length));
    }
    offset += length + 12;
}
assert.deepEqual([...inflateSync(Buffer.concat(idat))], [0, 0, 0, 255, 128, 0, 255, 0, 0, 255]);

const indexed = await source.image().png({ palette: true, colors: 2 }).blob();
assert.equal(indexed.type, 'image/png');
assert.equal((await indexed.bytes())[25], 3);
assert.deepEqual(await indexed.image().metadata(), { width: 2, height: 1, format: 'png' });
await assert.rejects(source.image({ maxPixels: 1 }).metadata(), { code: 'ERR_IMAGE_TOO_MANY_PIXELS' });
await assert.rejects(new Image(Uint8Array.of(1, 2)).bytes(), { code: 'ERR_IMAGE_UNKNOWN_FORMAT' });
assert.throws(() => source.image().rotate(45), { code: 'ERR_INVALID_ARG_TYPE' });
