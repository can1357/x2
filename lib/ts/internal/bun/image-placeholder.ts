// ThumbHash, Evan Wallace (public domain): https://github.com/evanw/thumbhash
import { type Raster } from "internal:bun/image-format";
import { resizeRaster } from "internal:bun/image-raster";

type Channel = { width: number; height: number; dc: number; ac: number[]; scale: number };

function cosines(length: number): Float64Array {
	const table = new Float64Array(length * 7);
	for (let f = 0; f < 7; f++) {
		for (let i = 0; i < length; i++) table[f * length + i] = Math.cos(Math.PI * f * (i + 0.5) / length);
	}
	return table;
}

function dct(samples: Float64Array, w: number, h: number, xBasis: Float64Array, yBasis: Float64Array, nx: number, ny: number): Channel {
	let dc = 0, scale = 0;
	const ac: number[] = [];
	for (let cy = 0; cy < ny; cy++) {
		for (let cx = 0; cx * ny < nx * (ny - cy); cx++) {
			let coefficient = 0;
			for (let y = 0, pos = 0; y < h; y++) {
				const fy = yBasis[cy * h + y];
				for (let x = 0; x < w; x++, pos++) coefficient += samples[pos] * xBasis[cx * w + x] * fy;
			}
			coefficient /= w * h;
			if (cx === 0 && cy === 0) dc = coefficient;
			else { ac.push(coefficient); scale = Math.max(scale, Math.abs(coefficient)); }
		}
	}
	return { width: nx, height: ny, dc, ac, scale };
}

function inverse(channel: Channel, x: number, y: number, w: number, h: number, xBasis: Float64Array, yBasis: Float64Array): number {
	let result = channel.dc;
	let pos = 0;
	for (let cy = 0; cy < channel.height; cy++) {
		const fy = yBasis[cy * h + y] * 2;
		for (let cx = cy === 0 ? 1 : 0; cx * channel.height < channel.width * (channel.height - cy); cx++) {
			result += channel.ac[pos++] * xBasis[cx * w + x] * fy;
		}
	}
	return result;
}

/** Round-trip the hash's channel precision; no packed bytes are needed for the internal-only hash. */
function quantize(channel: Channel, dcSteps: number, scaleSteps: number, chroma: boolean): void {
	channel.dc = chroma ? Math.round((channel.dc + 1) * dcSteps) / dcSteps - 1 : Math.round(channel.dc * dcSteps) / dcSteps;
	const scale = Math.round(channel.scale * scaleSteps) / scaleSteps * (chroma ? 1.25 : 1);
	for (let i = 0; i < channel.ac.length; i++) {
		channel.ac[i] = channel.scale === 0 ? 0 : (Math.round(7.5 + 7.5 * channel.ac[i] / channel.scale) / 7.5 - 1) * scale;
	}
}

export function placeholderRaster(source: Raster): Raster {
	const short = Math.min(source.width, source.height), long = Math.max(source.width, source.height);
	let image = source;
	if (long > 100) {
		const other = Math.max(1, Math.round(100 * short / long));
		image = resizeRaster(source, source.width > source.height ? 100 : other, source.height >= source.width ? 100 : other, "box");
	}
	const { rgba, width: w, height: h } = image;
	let avgR = 0, avgG = 0, avgB = 0, avgA = 0;
	for (let i = 0; i < rgba.length; i += 4) {
		const a = rgba[i + 3] / 255;
		avgR += a * rgba[i]; avgG += a * rgba[i + 1]; avgB += a * rgba[i + 2]; avgA += a;
	}
	if (avgA > 0) { avgR /= avgA; avgG /= avgA; avgB /= avgA; }
	const count = w * h, hasAlpha = avgA < count;
	const luma = new Float64Array(count), opponentP = new Float64Array(count), opponentQ = new Float64Array(count);
	const alpha = hasAlpha ? new Float64Array(count) : undefined;
	for (let i = 0, p = 0; p < count; i += 4, p++) {
		const a = rgba[i + 3] / 255;
		const r = (avgR * (1 - a) + rgba[i] * a) / 255;
		const g = (avgG * (1 - a) + rgba[i + 1] * a) / 255;
		const b = (avgB * (1 - a) + rgba[i + 2] * a) / 255;
		luma[p] = (r + g + b) / 3; opponentP[p] = (r + g) / 2 - b; opponentQ[p] = r - g;
		if (alpha) alpha[p] = a;
	}
	const n = hasAlpha ? 5 : 7;
	const nx = Math.max(3, Math.round(n * w / Math.max(w, h)));
	const ny = Math.max(3, Math.round(n * h / Math.max(w, h)));
	const inX = cosines(w), inY = cosines(h);
	const l = dct(luma, w, h, inX, inY, nx, ny);
	const p = dct(opponentP, w, h, inX, inY, 3, 3);
	const q = dct(opponentQ, w, h, inX, inY, 3, 3);
	const a = alpha ? dct(alpha, w, h, inX, inY, 5, 5) : undefined;
	quantize(l, 63, 31, false);
	quantize(p, 31.5, 63, true);
	quantize(q, 31.5, 63, true);
	if (a) quantize(a, 15, 15, false);
	const ratio = nx / ny;
	const width = ratio > 1 ? 32 : Math.round(32 * ratio);
	const height = ratio > 1 ? Math.round(32 / ratio) : 32;
	const out = new Uint8Array(width * height * 4), outX = cosines(width), outY = cosines(height);
	for (let y = 0, dst = 0; y < height; y++) {
		for (let x = 0; x < width; x++, dst += 4) {
			const lv = inverse(l, x, y, width, height, outX, outY);
			const pv = inverse(p, x, y, width, height, outX, outY);
			const qv = inverse(q, x, y, width, height, outX, outY);
			const av = a ? inverse(a, x, y, width, height, outX, outY) : 1;
			const b = lv - 2 * pv / 3, r = (3 * lv - b + qv) / 2;
			out[dst] = Math.max(0, Math.min(255, r * 255));
			out[dst + 1] = Math.max(0, Math.min(255, (r - qv) * 255));
			out[dst + 2] = Math.max(0, Math.min(255, b * 255));
			out[dst + 3] = Math.max(0, Math.min(255, av * 255));
		}
	}
	return { width, height, rgba: out };
}
