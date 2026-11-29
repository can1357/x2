import { allocateBytes, type Raster } from "internal:bun/image-format";

export type Filter = "box" | "bilinear" | "linear" | "lanczos3" | "mitchell" | "nearest" | "cubic" | "lanczos2" | "mks2013" | "mks2021";
export const filters: Filter[] = ["box", "bilinear", "linear", "lanczos3", "mitchell", "nearest", "cubic", "lanczos2", "mks2013", "mks2021"];
const radii = { box: 0.5, bilinear: 1, linear: 1, lanczos3: 3, mitchell: 2, nearest: 0.5, cubic: 2, lanczos2: 2, mks2013: 2.5, mks2021: 4.5 };

export type Resize = { width: number; height: number; filter: Filter; fit: "fill" | "inside"; withoutEnlargement: boolean };
export type Modulate = { brightness: number; saturation: number };

export function resizeSize(r: Resize, w: number, h: number): [number, number] {
	let width = r.width;
	let height = r.height || Math.min(0x3ffff, Math.max(1, Math.floor(width * h / w)));
	if (r.fit === "inside") {
		const scale = Math.min(width / w, height / h);
		width = Math.max(1, Math.round(w * scale));
		height = Math.max(1, Math.round(h * scale));
	}
	return r.withoutEnlargement && (width > w || height > h) ? [w, h] : [width, height];
}

function sinc(x: number): number {
	if (x < 1e-8) return 1;
	const t = Math.PI * x;
	return Math.sin(t) / t;
}

function bcCubic(b: number, c: number, x: number): number {
	const xx = x * x;
	if (x < 1) return ((12 - 9 * b - 6 * c) * xx * x + (-18 + 12 * b + 6 * c) * xx + 6 - 2 * b) / 6;
	if (x < 2) return ((-b - 6 * c) * xx * x + (6 * b + 30 * c) * xx + (-12 * b - 48 * c) * x + 8 * b + 24 * c) / 6;
	return 0;
}

function kernel(filter: Filter, signed: number): number {
	if (filter === "box" || filter === "nearest") return signed > -0.5 && signed <= 0.5 ? 1 : 0;
	const x = Math.abs(signed);
	switch (filter) {
		case "bilinear": case "linear": return Math.max(0, 1 - x);
		case "lanczos2": case "lanczos3": {
			const radius = radii[filter];
			return x < radius ? sinc(x) * sinc(x / radius) : 0;
		}
		case "mitchell": return bcCubic(1 / 3, 1 / 3, x);
		case "cubic": return bcCubic(0, 0.5, x);
		case "mks2013":
			if (x >= 2.5) return 0;
			if (x >= 1.5) return -(x - 2.5) * (x - 2.5) / 8;
			if (x >= 0.5) return (4 * x * x - 11 * x + 7) / 4;
			return 17 / 16 - 7 * x * x / 4;
		case "mks2021":
			if (x >= 4.5) return 0;
			if (x >= 3.5) return -(4 * x * x - 36 * x + 81) / 1152;
			if (x >= 2.5) return (4 * x * x - 27 * x + 45) / 144;
			if (x >= 1.5) return -(24 * x * x - 113 * x + 130) / 144;
			if (x >= 0.5) return (140 * x * x - 379 * x + 239) / 144;
			return 577 / 576 - 239 * x * x / 144;
	}
}

function roundEven(n: number): number {
	const low = Math.floor(n);
	return n - low === 0.5 ? low + (low & 1) : Math.round(n);
}

/** Bun's 14-bit fixed-point weights, with exact normalization for a constant field. */
function weights(from: number, to: number, filter: Filter) {
	const scale = to / from;
	const fscale = filter === "nearest" ? 1 : Math.min(1, scale);
	const support = Math.min(radii[filter] / fscale, 127);
	const stride = Math.min(from, Math.ceil(support) * 2 + 2);
	const values = new Int16Array(to * stride);
	const starts = new Int32Array(to);
	const sizes = new Uint16Array(to);
	const float = new Float64Array(stride);
	for (let i = 0, base = 0; i < to; i++, base += stride) {
		const center = (i + 0.5) / scale - 0.5;
		const start = Math.max(0, Math.floor(center - support + 0.5));
		const end = Math.min(from - 1, Math.floor(center + support + 0.5));
		const count = end - start + 1;
		starts[i] = start;
		sizes[i] = count;
		let sum = 0;
		for (let k = 0; k < count; k++) {
			const w = kernel(filter, (start + k - center) * fscale);
			float[k] = w;
			sum += w;
		}
		const inv = sum === 0 ? 0 : 1 / sum;
		let quantized = 0;
		let dominant = base;
		for (let k = 0; k < count; k++) {
			const weight = Math.max(-32768, Math.min(32767, roundEven(float[k] * inv * 16384)));
			values[base + k] = weight;
			quantized += weight;
			if (Math.abs(weight) > Math.abs(values[dominant])) dominant = base + k;
		}
		values[dominant] += 16384 - quantized;
	}
	return { values, starts, sizes, stride };
}

function clampByte(n: number): number { return Math.max(0, Math.min(255, n)); }

/** Separable resize, including the intermediate byte rounding of the native kernel. */
export function resizeRaster(image: Raster, width: number, height: number, filter: Filter): Raster {
	const { width: w, height: h, rgba } = image;
	if (w === width && h === height) return image;
	let source = rgba;
	if (w !== width) {
		const horizontal = weights(w, width, filter);
		const mid = allocateBytes(width * h * 4);
		let dest = 0;
		for (let y = 0; y < h; y++) {
			for (let x = 0; x < width; x++, dest += 4) {
				let src = (y * w + horizontal.starts[x]) * 4;
				let k = x * horizontal.stride;
				const end = k + horizontal.sizes[x];
				let r = 8192, g = 8192, b = 8192, a = 8192;
				for (; k < end; k++, src += 4) {
					const weight = horizontal.values[k];
					r += rgba[src] * weight;
					g += rgba[src + 1] * weight;
					b += rgba[src + 2] * weight;
					a += rgba[src + 3] * weight;
				}
				mid[dest] = clampByte(r >> 14);
				mid[dest + 1] = clampByte(g >> 14);
				mid[dest + 2] = clampByte(b >> 14);
				mid[dest + 3] = clampByte(a >> 14);
			}
		}
		source = mid;
	}
	if (h === height) return { ...image, width, rgba: source };
	const out = allocateBytes(width * height * 4);
	const v = weights(h, height, filter);
	const row = width * 4;
	let dest = 0;
	for (let y = 0; y < height; y++) {
		const start = v.starts[y] * row;
		const base = y * v.stride;
		const end = base + v.sizes[y];
		for (let x = 0; x < row; x++, dest++) {
			let sum = 8192;
			for (let k = base, src = start + x; k < end; k++, src += row) sum += v.values[k] * source[src];
			out[dest] = clampByte(sum >> 14);
		}
	}
	return { ...image, width, height, rgba: out };
}

/** Mirrors and rotation compose into one pixel permutation. */
export function rotateRaster(image: Raster, degrees: number, flip: boolean, flop: boolean): Raster {
	if (degrees === 0 && !flip && !flop) return image;
	const { width: w, height: h, rgba } = image;
	const swap = degrees === 90 || degrees === 270;
	const width = swap ? h : w;
	const height = swap ? w : h;
	const out = allocateBytes(rgba.length);
	for (let y = 0, dst = 0; y < height; y++) {
		const dy = flip ? height - 1 - y : y;
		for (let x = 0; x < width; x++, dst += 4) {
			const dx = flop ? width - 1 - x : x;
			let sx = dx;
			let sy = dy;
			if (degrees === 90) { sx = dy; sy = h - 1 - dx; }
			else if (degrees === 180) { sx = w - 1 - dx; sy = h - 1 - dy; }
			else if (degrees === 270) { sx = w - 1 - dy; sy = dx; }
			const src = (sy * w + sx) * 4;
			out[dst] = rgba[src];
			out[dst + 1] = rgba[src + 1];
			out[dst + 2] = rgba[src + 2];
			out[dst + 3] = rgba[src + 3];
		}
	}
	return { ...image, width, height, rgba: out };
}

export function orient(image: Raster, tag: number): Raster {
	switch (tag) {
		case 2: return rotateRaster(image, 0, false, true);
		case 3: return rotateRaster(image, 180, false, false);
		case 4: return rotateRaster(image, 0, true, false);
		case 5: return rotateRaster(image, 90, false, true);
		case 6: return rotateRaster(image, 90, false, false);
		case 7: return rotateRaster(image, 90, true, false);
		case 8: return rotateRaster(image, 270, false, false);
		default: return image;
	}
}

export function modulate(rgba: Uint8Array, options: Modulate): void {
	const { brightness, saturation } = options;
	if (brightness === 1 && saturation === 1) return;
	for (let i = 0; i < rgba.length; i += 4) {
		const r = rgba[i], g = rgba[i + 1], b = rgba[i + 2];
		const luma = r * 0.299 + g * 0.587 + b * 0.114;
		rgba[i] = clampByte(Math.round((luma + (r - luma) * saturation) * brightness));
		rgba[i + 1] = clampByte(Math.round((luma + (g - luma) * saturation) * brightness));
		rgba[i + 2] = clampByte(Math.round((luma + (b - luma) * saturation) * brightness));
	}
}
