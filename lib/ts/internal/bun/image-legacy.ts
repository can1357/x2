import { allocateBytes, dataView, guardPixels, imageError, type Raster } from "internal:bun/image-format";

function bmpHeader(bytes: Uint8Array) {
	if (bytes.length < 54) throw imageError("ERR_IMAGE_DECODE_FAILED");
	const view = dataView(bytes);
	const offset = view.getUint32(10, true), header = view.getUint32(14, true);
	const width = view.getInt32(18, true), signedHeight = view.getInt32(22, true);
	const bpp = view.getUint16(28, true), compression = view.getUint32(30, true);
	if (header < 40 || header + 14 > bytes.length || width <= 0 || signedHeight === 0 || signedHeight === -0x80000000 || (bpp !== 24 && bpp !== 32) || (compression !== 0 && compression !== 3)) throw imageError("ERR_IMAGE_DECODE_FAILED");
	const masks = [0xff0000, 0xff00, 0xff, 0];
	if (compression === 3) {
		if (bytes.length < 66) throw imageError("ERR_IMAGE_DECODE_FAILED");
		for (let i = 0; i < 3; i++) masks[i] = view.getUint32(54 + i * 4, true);
		if (header >= 108) masks[3] = view.getUint32(66, true);
	}
	const channels = masks.map((mask) => {
		if (!mask) return { mask, shift: 0, run: 0 };
		const shift = 31 - Math.clz32(mask & -mask);
		const run = mask >>> shift;
		if (run > 255 || (run & (run + 1)) !== 0) throw imageError("ERR_IMAGE_DECODE_FAILED");
		return { mask, shift, run };
	});
	return { width, height: Math.abs(signedHeight), topDown: signedHeight < 0, step: bpp / 8, offset, channels };
}

export function bmpSize(bytes: Uint8Array): [number, number] {
	const { width, height } = bmpHeader(bytes);
	return [width, height];
}

export function decodeBmp(bytes: Uint8Array, maxPixels: number): Raster {
	const { width, height, topDown, step, offset, channels } = bmpHeader(bytes);
	guardPixels(width, height, maxPixels);
	const row = Math.ceil(width * step / 4) * 4;
	if (offset + row * height > bytes.length) throw imageError("ERR_IMAGE_DECODE_FAILED");
	const view = dataView(bytes), rgba = allocateBytes(width * height * 4);
	for (let y = 0, d = 0; y < height; y++) {
		let p = offset + (topDown ? y : height - 1 - y) * row;
		for (let x = 0; x < width; x++, p += step) {
			const pixel = step === 4 ? view.getUint32(p, true) : bytes[p] + (bytes[p + 1] << 8) + (bytes[p + 2] << 16);
			for (const { mask, shift, run } of channels) rgba[d++] = run ? (((pixel & mask) >>> shift) * 255) / run : 255;
		}
	}
	return { width, height, rgba };
}

const GIF_INTERLACE = [[0, 8], [4, 8], [2, 4], [1, 2]];
const GIF_SCAN = [[0, 1]];

function gifFrame(bytes: Uint8Array) {
	if (bytes.length < 13) return undefined;
	const size = (flags: number) => (flags & 128) !== 0 ? (2 << (flags & 7)) * 3 : 0;
	const globalSize = size(bytes[10]);
	const view = dataView(bytes);
	let transparent = -1;
	for (let i = 13 + globalSize; i < bytes.length;) {
		const marker = bytes[i++];
		if (marker === 0x21) {
			const label = bytes[i++];
			if (label === 0xf9 && i + 6 <= bytes.length && bytes[i] === 4 && (bytes[i + 1] & 1) !== 0) transparent = bytes[i + 4];
			while (i < bytes.length) {
				const n = bytes[i++];
				if (n === 0) break;
				i += n;
			}
			continue;
		}
		if (marker !== 0x2c || i + 9 >= bytes.length) return undefined;
		const width = view.getUint16(i + 4, true), height = view.getUint16(i + 6, true);
		const flags = bytes[i + 8], localSize = size(flags);
		i += 9;
		if (width === 0 || height === 0 || i + localSize >= bytes.length || (localSize === 0 && globalSize === 0)) return undefined;
		const table = localSize ? bytes.subarray(i, i + localSize) : bytes.subarray(13, 13 + globalSize);
		i += localSize;
		const minCode = Math.max(2, Math.min(11, bytes[i++]));
		return { width, height, transparent, table, pos: i, minCode, interlaced: (flags & 64) !== 0 };
	}
	return undefined;
}

export function gifSize(bytes: Uint8Array): [number, number] {
	const frame = gifFrame(bytes);
	if (frame) return [frame.width, frame.height];
	if (bytes.length < 10) throw imageError("ERR_IMAGE_DECODE_FAILED");
	const view = dataView(bytes);
	return [view.getUint16(6, true), view.getUint16(8, true)];
}

export function decodeGif(bytes: Uint8Array, maxPixels: number): Raster {
	const frame = gifFrame(bytes);
	if (!frame) throw imageError("ERR_IMAGE_DECODE_FAILED");
	const { width, height, transparent, minCode, table, interlaced } = frame;
	guardPixels(width, height, maxPixels);
	const count = width * height;
	const indices = allocateBytes(count);
	const prefix = new Uint16Array(4096), suffix = new Uint8Array(4096), stack = new Uint8Array(4096);
	const clear = 1 << minCode, eoi = clear + 1;
	let available = eoi + 1, codeBits = minCode + 1, previous = -1;
	let input = frame.pos, block = 0, bits = 0, accumulator = 0, written = 0;
	while (written < count) {
		while (bits < codeBits && input < bytes.length) {
			if (block === 0) {
				block = bytes[input++];
				if (block === 0 || input >= bytes.length) { input = bytes.length; break; }
			}
			accumulator |= bytes[input++] << bits;
			block--;
			bits += 8;
		}
		if (bits < codeBits) break;
		const code = accumulator & ((1 << codeBits) - 1);
		accumulator >>>= codeBits;
		bits -= codeBits;
		if (code === clear) {
			available = eoi + 1; codeBits = minCode + 1; previous = -1;
			continue;
		}
		if (code === eoi) break;
		const repeated = code === available;
		if (code > available || (repeated && previous < 0)) throw imageError("ERR_IMAGE_DECODE_FAILED");
		let c = repeated ? previous : code, depth = 0;
		while (c >= clear) { stack[depth++] = suffix[c]; c = prefix[c]; }
		const first = c & 255;
		indices[written++] = first;
		while (depth > 0 && written < count) indices[written++] = stack[--depth];
		if (repeated && written < count) indices[written++] = first;
		if (previous >= 0 && available < 4096) {
			prefix[available] = previous; suffix[available] = first;
			available++;
			if (available === (1 << codeBits) && codeBits < 12) codeBits++;
		}
		previous = code;
	}
	if (transparent > 0 && written < count) indices.fill(transparent, written);
	const rgba = allocateBytes(count * 4);
	let src = 0;
	for (const [start, step] of interlaced ? GIF_INTERLACE : GIF_SCAN) {
		for (let y = start; y < height; y += step) {
			let dst = y * width * 4;
			for (let x = 0; x < width; x++, dst += 4) {
				const index = indices[src++];
				if (index === transparent) continue;
				const p = index * 3;
				rgba[dst] = table[p]; rgba[dst + 1] = table[p + 1]; rgba[dst + 2] = table[p + 2]; rgba[dst + 3] = 255;
			}
		}
	}
	return { width, height, rgba };
}
