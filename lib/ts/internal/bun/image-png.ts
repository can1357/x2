import type * as Zlib from "node:zlib";
import * as natives from "internal:modules";
import { allocateBytes, dataView, guardPixels, imageError, matches, putASCII, type Encoding, type Raster } from "internal:bun/image-format";

const SIGNATURE = "\x89PNG\r\n\x1a\n";
const ADAM7 = [[0, 0, 8, 8], [4, 0, 8, 8], [0, 4, 4, 8], [2, 0, 4, 4], [0, 2, 2, 4], [1, 0, 2, 2], [0, 1, 1, 2]];
const PASS = [[0, 0, 1, 1]];

export function pngSize(bytes: Uint8Array): [number, number] {
	if (bytes.length < 24) throw imageError("ERR_IMAGE_DECODE_FAILED");
	const view = dataView(bytes);
	return [view.getUint32(16), view.getUint32(20)];
}

function paeth(a: number, b: number, c: number): number {
	const da = Math.abs(b - c), db = Math.abs(a - c), dc = Math.abs(a + b - 2 * c);
	return da <= db && da <= dc ? a : db <= dc ? b : c;
}

function predict(filter: number, a: number, b: number, c: number): number {
	switch (filter) {
		case 1: return a;
		case 2: return b;
		case 3: return (a + b) >> 1;
		case 4: return paeth(a, b, c);
		default: return 0;
	}
}

// `node:zlib` loads on first use: importing `Bun` (which has `Image`) needs no codec.
let zlibModule: typeof Zlib.default | undefined;
const zlib = (): typeof Zlib.default => zlibModule ??= natives.builtin("node:zlib");

function inflate(input: Uint8Array, limit: number, finishFlush: number): Uint8Array {
	const cmf = input[0], flg = input[1];
	if (input.length < 2 || (cmf & 15) !== 8 || cmf >> 4 > 7 || (flg & 32) !== 0 || ((cmf << 8) + flg) % 31 !== 0) throw imageError("ERR_IMAGE_DECODE_FAILED");
	// Bun deliberately ignores both PNG CRCs and the zlib Adler-32 trailer.
	try { return zlib().inflateRawSync(input.subarray(2), { maxOutputLength: limit, finishFlush }); }
	catch { throw imageError("ERR_IMAGE_DECODE_FAILED"); }
}

export function decodePng(bytes: Uint8Array, maxPixels: number): Raster {
	const [width, height] = pngSize(bytes);
	guardPixels(width, height, maxPixels);
	const view = dataView(bytes);
	if (bytes.length < 33 || view.getUint32(8) !== 13 || !matches(bytes, 12, "IHDR")) throw imageError("ERR_IMAGE_DECODE_FAILED");
	const depth = bytes[24], color = bytes[25], interlaced = bytes[28];
	const channels = [1, 0, 3, 1, 2, 0, 4][color];
	const depths = color === 0 ? [1, 2, 4, 8, 16] : color === 3 ? [1, 2, 4, 8] : [8, 16];
	if (!channels || !depths.includes(depth) || bytes[26] !== 0 || bytes[27] !== 0 || interlaced > 1) throw imageError("ERR_IMAGE_DECODE_FAILED");
	const bits = channels * depth;
	if (Math.ceil(width * bits / 8) >= 0x100000000) throw imageError("ERR_IMAGE_TOO_MANY_PIXELS");
	let palette: Uint8Array | undefined;
	let alpha: Uint8Array | undefined;
	let icc: Uint8Array | undefined;
	let total = 0;
	const idat: Uint8Array[] = [];
	for (let i = 33; i + 8 <= bytes.length;) {
		const length = view.getUint32(i), start = i + 8, end = start + length;
		const tag = view.getUint32(i + 4);
		if (idat.length !== 0 && tag !== 0x49444154) break; // first consecutive IDAT stream
		if (length > 0x7fffffff || end > bytes.length || (tag !== 0x49444154 && end + 4 > bytes.length)) throw imageError("ERR_IMAGE_DECODE_FAILED");
		if (tag === 0x49444154) { // IDAT
			idat.push(bytes.subarray(start, end));
			total += length;
		} else if (tag === 0x504c5445) { // PLTE
			if (length === 0 || length > 768 || length % 3 !== 0) throw imageError("ERR_IMAGE_DECODE_FAILED");
			palette = bytes.subarray(start, end);
		} else if (tag === 0x74524e53) { // tRNS
			if ((color === 0 && length === 2) || (color === 2 && length === 6) || (color === 3 && palette && length <= palette.length / 3)) alpha = bytes.subarray(start, end);
		} else if (tag === 0x69434350) { // iCCP
			let zero = start;
			while (zero < end && zero < start + 80 && bytes[zero] !== 0) zero++;
			if (zero > start && zero < start + 80 && zero + 2 < end && bytes[zero] === 0 && bytes[zero + 1] === 0) {
				icc = inflate(bytes.subarray(zero + 2, end), Math.min(0x7fffffff, Math.max(8 << 20, maxPixels * 4)), zlib().constants.Z_FINISH);
			}
		} else if ((bytes[i + 4] & 32) === 0) {
			throw imageError("ERR_IMAGE_DECODE_FAILED");
		}
		i = end + 4;
	}
	if (idat.length === 0 || (color === 3 && !palette)) throw imageError("ERR_IMAGE_DECODE_FAILED");
	let compressed = idat[0];
	if (idat.length > 1) {
		compressed = allocateBytes(total);
		let p = 0;
		for (const chunk of idat) { compressed.set(chunk, p); p += chunk.length; }
	}
	const passes = [];
	let expected = 0;
	for (const [x, y, dx, dy] of interlaced ? ADAM7 : PASS) {
		const w = Math.ceil((width - x) / dx), h = Math.ceil((height - y) / dy);
		if (w <= 0 || h <= 0) continue;
		const row = Math.ceil(w * bits / 8);
		passes.push({ x, y, dx, dy, w, h, row });
		expected += (row + 1) * h;
	}
	if (expected > 0xffffffff) throw imageError("ERR_OUT_OF_MEMORY");
	const raw = inflate(compressed, expected, zlib().constants.Z_SYNC_FLUSH);
	if (raw.length !== expected) throw imageError("ERR_IMAGE_DECODE_FAILED");
	const rgba = allocateBytes(width * height * 4);
	const bpp = Math.ceil(bits / 8);
	const max = 2 ** depth - 1;
	const transparent = alpha && color !== 3 ? dataView(alpha) : undefined;
	const tr = transparent?.getUint16(0);
	const tg = color === 2 ? transparent?.getUint16(2) : undefined;
	const tb = color === 2 ? transparent?.getUint16(4) : undefined;
	let rowType = 0;
	for (const pass of passes) {
		const { row } = pass;
		for (let y = 0; y < pass.h; y++, rowType += row + 1) {
			const filter = raw[rowType], start = rowType + 1;
			if (filter > 4) throw imageError("ERR_IMAGE_DECODE_FAILED");
			if (filter !== 0) {
				const prior = rowType - row;
				for (let k = 0; k < row; k++) {
					const left = k >= bpp ? raw[start + k - bpp] : 0;
					const up = y > 0 ? raw[prior + k] : 0;
					const upLeft = y > 0 && k >= bpp ? raw[prior + k - bpp] : 0;
					raw[start + k] += predict(filter, left, up, upLeft);
				}
			}
			let target = ((pass.y + y * pass.dy) * width + pass.x) * 4;
			if (color === 6 && depth === 8 && pass.dx === 1) {
				rgba.set(raw.subarray(start, start + row), target);
				continue;
			}
			for (let x = 0; x < pass.w; x++, target += 4 * pass.dx) {
				const offset = start + Math.floor(x * bits / 8);
				const first = depth === 8 ? raw[offset] : depth === 16 ? (raw[offset] << 8) | raw[offset + 1] : (raw[offset] >> (8 - depth - (x * depth) % 8)) & max;
				let a = 255;
				if (color === 3 && palette !== undefined) {
					const c = first * 3;
					rgba[target] = palette[c]; rgba[target + 1] = palette[c + 1]; rgba[target + 2] = palette[c + 2];
					a = alpha?.[first] ?? 255;
				} else if (color === 0 || color === 4) {
					const grey = depth === 16 ? first >> 8 : (first * 255) / max;
					rgba[target] = grey; rgba[target + 1] = grey; rgba[target + 2] = grey;
					a = color === 4 ? raw[offset + depth / 8] : first === tr ? 0 : 255;
				} else {
					const step = depth / 8;
					rgba[target] = raw[offset]; rgba[target + 1] = raw[offset + step]; rgba[target + 2] = raw[offset + step * 2];
					if (color === 6) a = raw[offset + step * 3];
					else if (first === tr) {
						const g = step === 1 ? raw[offset + 1] : raw[offset + 2] * 256 + raw[offset + 3];
						const b = step === 1 ? raw[offset + 2] : raw[offset + 4] * 256 + raw[offset + 5];
						if (g === tg && b === tb) a = 0;
					}
				}
				rgba[target + 3] = a;
			}
		}
	}
	return { width, height, rgba, icc };
}

/** Median cut over RGBA, followed by nearest palette lookup with optional serpentine diffusion. */
function quantize({ rgba, width, height }: Raster, limit: number, dither: boolean) {
	const count = width * height;
	const order = new Uint32Array(count);
	for (let i = 0; i < count; i++) order[i] = i;
	function measure(lo: number, hi: number) {
		const min = [255, 255, 255, 255], max = [0, 0, 0, 0];
		for (let i = lo; i < hi; i++) {
			const off = order[i] * 4;
			for (let c = 0; c < 4; c++) {
				const v = rgba[off + c];
				if (v < min[c]) min[c] = v;
				if (v > max[c]) max[c] = v;
			}
		}
		let range = -1, channel = 0;
		for (let c = 0; c < 4; c++) if (max[c] - min[c] > range) { range = max[c] - min[c]; channel = c; }
		return { lo, hi, range, channel };
	}
	const boxes = [measure(0, count)];
	let scratch: Uint32Array | undefined;
	const bins = new Uint32Array(256);
	while (boxes.length < limit) {
		let pick = 0;
		for (let i = 1; i < boxes.length; i++) if (boxes[i].range > boxes[pick].range) pick = i;
		const { lo, hi, range, channel } = boxes[pick];
		if (range <= 0) break;
		// Counting sort by the selected 8-bit channel, then split at the pixel median.
		scratch ??= new Uint32Array(count);
		bins.fill(0);
		for (let i = lo; i < hi; i++) bins[rgba[order[i] * 4 + channel]]++;
		for (let c = 0, i = lo; c < 256; c++) { const n = bins[c]; bins[c] = i; i += n; }
		for (let i = lo; i < hi; i++) {
			const index = order[i];
			scratch[bins[rgba[index * 4 + channel]]++] = index;
		}
		order.set(scratch.subarray(lo, hi), lo);
		const mid = lo + Math.floor((hi - lo) / 2);
		boxes[pick] = measure(lo, mid);
		boxes.push(measure(mid, hi));
	}
	const palette = new Uint8Array(boxes.length * 4);
	for (let i = 0; i < boxes.length; i++) {
		const { lo, hi } = boxes[i];
		for (let c = 0; c < 4; c++) {
			let total = 0;
			for (let p = lo; p < hi; p++) total += rgba[order[p] * 4 + c];
			palette[4 * i + c] = Math.round(total / (hi - lo));
		}
	}
	const indices = allocateBytes(count);
	const candidate = new Int32Array(4), clamped = new Uint8ClampedArray(4);
	let current = dither ? new Int32Array(width * 4) : undefined;
	let next = dither ? new Int32Array(width * 4) : undefined;
	for (let y = 0; y < height; y++) {
		const step = dither && (y & 1) ? -1 : 1;
		for (let x = step === 1 ? 0 : width - 1; x >= 0 && x < width; x += step) {
			const index = y * width + x, offset = x * 4;
			for (let c = 0; c < 4; c++) {
				candidate[c] = rgba[index * 4 + c] + (current?.[offset + c] ?? 0);
				clamped[c] = candidate[c];
			}
			let best = 0, distance = Infinity;
			for (let p = 0; p < palette.length; p += 4) {
				let d = 0;
				for (let c = 0; c < 4; c++) { const e = clamped[c] - palette[p + c]; d += e * e; }
				if (d < distance) { best = p; distance = d; if (d === 0) break; }
			}
			indices[index] = best / 4;
			if (current && next) for (let c = 0; c < 4; c++) {
				const error = candidate[c] - palette[best + c];
				const forward = x + step, back = x - step;
				if (forward >= 0 && forward < width) {
					current[forward * 4 + c] += (error * 7) >> 4;
					next[forward * 4 + c] += error >> 4;
				}
				if (back >= 0 && back < width) next[back * 4 + c] += (error * 3) >> 4;
				next[offset + c] += (error * 5) >> 4;
			}
		}
		if (current && next) { const old = current; current = next; next = old; next.fill(0); }
	}
	return { indices, palette };
}

function pngScanlines(pixels: Uint8Array, width: number, height: number, step: number, filterRows: boolean): Uint8Array {
	const row = width * step;
	const raw = allocateBytes(height * (row + 1));
	const candidate = filterRows ? allocateBytes(row) : undefined;
	for (let y = 0, pos = 0, dst = 0; y < height; y++, pos += row, dst += row + 1) {
		raw.set(pixels.subarray(pos, pos + row), dst + 1);
		if (!candidate) continue;
		let best = 0;
		for (let i = 0; i < row; i++) { const value = pixels[pos + i]; best += Math.min(value, 256 - value); }
		for (let filter = 1; filter <= 4; filter++) {
			let score = 0;
			for (let i = 0; i < row; i++) {
				const left = i >= step ? pixels[pos + i - step] : 0;
				const up = y > 0 ? pixels[pos + i - row] : 0;
				const upLeft = y > 0 && i >= step ? pixels[pos + i - row - step] : 0;
				const value = (pixels[pos + i] - predict(filter, left, up, upLeft)) & 255;
				candidate[i] = value;
				score += Math.min(value, 256 - value);
			}
			if (score < best) { best = score; raw[dst] = filter; raw.set(candidate, dst + 1); }
		}
	}
	return raw;
}

export function encodePng(image: Raster, options: Encoding): Uint8Array {
	const { width, height, rgba, icc } = image;
	const header = new Uint8Array(13), headerView = dataView(header);
	headerView.setUint32(0, width);
	headerView.setUint32(4, height);
	header[8] = 8;
	header[9] = options.palette ? 3 : 6;
	const chunks: [string, Uint8Array][] = [["IHDR", header]];
	if (icc?.length) {
		const compressed = zlib().deflateSync(icc);
		const payload = allocateBytes(13 + compressed.length);
		putASCII(payload, 0, "ICC Profile");
		payload.set(compressed, 13);
		chunks.push(["iCCP", payload]);
	}
	let pixels = rgba, step = 4;
	if (options.palette) {
		const { indices, palette } = quantize(image, options.colors, options.dither);
		const count = palette.length / 4;
		const rgb = new Uint8Array(count * 3), alpha = new Uint8Array(count);
		for (let i = 0; i < count; i++) {
			rgb[i * 3] = palette[i * 4]; rgb[i * 3 + 1] = palette[i * 4 + 1]; rgb[i * 3 + 2] = palette[i * 4 + 2];
			alpha[i] = palette[i * 4 + 3];
		}
		chunks.push(["PLTE", rgb]);
		if (alpha.some((value) => value !== 255)) chunks.push(["tRNS", alpha]);
		pixels = indices;
		step = 1;
	}
	const compressed = zlib().deflateSync(pngScanlines(pixels, width, height, step, step !== 1 && options.compressionLevel !== 0), { level: options.compressionLevel });
	for (let p = 0; p < compressed.length; p += 8192) chunks.push(["IDAT", compressed.subarray(p, p + 8192)]);
	chunks.push(["IEND", new Uint8Array(0)]);
	let length = 8;
	for (const [, bytes] of chunks) length += 12 + bytes.length;
	const out = allocateBytes(length), view = dataView(out);
	putASCII(out, 0, SIGNATURE);
	let p = 8;
	for (const [name, bytes] of chunks) {
		view.setUint32(p, bytes.length);
		putASCII(out, p + 4, name);
		out.set(bytes, p + 8);
		const end = p + 8 + bytes.length;
		view.setUint32(end, zlib().crc32(out.subarray(p + 4, end)));
		p = end + 4;
	}
	return out;
}
