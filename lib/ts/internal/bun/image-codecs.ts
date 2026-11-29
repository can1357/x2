import { codecPaths, foreignBytes, loadImageLibrary, symbol, type Address, type NativeLibrary, type Pointer } from "internal:bun/image-ffi";
import { allocateBytes, dataView, guardPixels, imageError, jpegSegments, matches, putASCII, type Encoding, type Raster } from "internal:bun/image-format";

const QUALITY = 3, SUBSAMPLING = 4, JPEG_WIDTH = 5, JPEG_HEIGHT = 6, COLORSPACE = 8, PROGRESSIVE = 12, SCAN_LIMIT = 13, MAX_PIXELS = 24;
const RGBA = 7, CMYK = 11, CS_CMYK = 3, CS_YCCK = 4, YUV_420 = 2;

type Turbo3 = {
	tj3Init(type: number): Pointer;
	tj3Destroy(handle: number): void;
	tj3Set(handle: number, parameter: number, value: number): number;
	tj3Get(handle: number, parameter: number): number;
	tj3GetErrorCode(handle: number): number;
	tj3DecompressHeader(handle: number, input: Uint8Array, size: number): number;
	tj3Decompress8(handle: number, input: Uint8Array, size: number, pixels: Uint8Array, stride: number, rgb: number): number;
	tj3SetScalingFactor(handle: number, scale: number): number;
	tj3Compress8(handle: number, pixels: Uint8Array, width: number, pitch: number, height: number, format: number, output: Uint8Array, size: Uint8Array): number;
	tj3SetICCProfile(handle: number, profile: Uint8Array, length: number): number;
	tj3Free(pointer: number): void;
};
let turbo3: NativeLibrary<Turbo3> | null | undefined;

type Turbo2 = {
	tjInitDecompress(): Pointer;
	tjInitCompress(): Pointer;
	tjDestroy(handle: number): number;
	tjGetErrorCode(handle: number): number;
	tjDecompressHeader3(handle: number, input: Uint8Array, size: number, width: Address, height: Address, subsamp: Address, color: Address): number;
	tjDecompress2(handle: number, input: Uint8Array, size: number, pixels: Uint8Array, width: number, stride: number, height: number, rgb: number, flags: number): number;
	tjCompress2(handle: number, pixels: Uint8Array, width: number, pitch: number, height: number, format: number, output: Uint8Array, size: Uint8Array, subsamp: number, quality: number, flags: number): number;
	tjFree(pointer: number): void;
};
let turbo2: NativeLibrary<Turbo2> | null | undefined;

function jpegLibrary(): { version: 3; api: Turbo3 } | { version: 2; api: Turbo2 } | null {
	if (turbo3 === undefined) turbo3 = loadImageLibrary<Turbo3>(codecPaths("jpeg-turbo", "turbojpeg", 0), {
		tj3Init: symbol("ptr", "i32"),
		tj3Destroy: symbol("void", "ptr"),
		tj3Set: symbol("i32", "ptr", "i32", "i32"),
		tj3Get: symbol("i32", "ptr", "i32"),
		tj3GetErrorCode: symbol("i32", "ptr"),
		tj3DecompressHeader: symbol("i32", "ptr", "ptr", "u64_fast"),
		tj3Decompress8: symbol("i32", "ptr", "ptr", "u64_fast", "ptr", "i32", "i32"),
		// tjscalingfactor is two adjacent 32-bit integers, passed in one register on both supported 64-bit ABIs.
		tj3SetScalingFactor: symbol("i32", "ptr", "u64_fast"),
		tj3Compress8: symbol("i32", "ptr", "ptr", "i32", "i32", "i32", "i32", "ptr", "ptr"),
		tj3SetICCProfile: symbol("i32", "ptr", "ptr", "u64_fast"),
		tj3Free: symbol("void", "ptr"),
	});
	if (turbo3) return { version: 3, api: turbo3.symbols };
	if (turbo2 === undefined) turbo2 = loadImageLibrary<Turbo2>(codecPaths("jpeg-turbo", "turbojpeg", 0), {
		tjInitDecompress: symbol("ptr"),
		tjInitCompress: symbol("ptr"),
		tjDestroy: symbol("i32", "ptr"),
		tjGetErrorCode: symbol("i32", "ptr"),
		tjDecompressHeader3: symbol("i32", "ptr", "ptr", "u64_fast", "ptr", "ptr", "ptr", "ptr"),
		tjDecompress2: symbol("i32", "ptr", "ptr", "u64_fast", "ptr", "i32", "i32", "i32", "i32", "i32"),
		tjCompress2: symbol("i32", "ptr", "ptr", "i32", "i32", "i32", "i32", "ptr", "ptr", "i32", "i32", "i32"),
		tjFree: symbol("void", "ptr"),
	});
	return turbo2 ? { version: 2, api: turbo2.symbols } : null;
}

function jpegProfile(input: Uint8Array): Uint8Array | undefined {
	const header = "ICC_PROFILE\0";
	const chunks: Uint8Array[] = [];
	let count = 0, size = 0, found = 0;
	for (const { marker, offset, length } of jpegSegments(input)) {
		if (marker !== 0xe2 || length <= 14 || !matches(input, offset, header)) continue;
		const index = input[offset + 12];
		const parts = input[offset + 13];
		if (!index || index > parts || (count && count !== parts) || chunks[index - 1] !== undefined) return undefined;
		count = parts;
		chunks[index - 1] = input.subarray(offset + 14, offset + length);
		size += length - 14;
		found++;
	}
	if (!count || count !== found) return undefined;
	if (count === 1) return chunks[0];
	const out = allocateBytes(size);
	let offset = 0;
	for (const chunk of chunks) { out.set(chunk, offset); offset += chunk.length; }
	return out;
}

/** Adds ICC markers for backends whose encoder cannot attach a profile itself. */
function withJpegProfile(jpeg: Uint8Array, icc: Uint8Array | undefined): Uint8Array {
	if (!icc?.length) return jpeg;
	const chunkLimit = 65519, count = Math.ceil(icc.length / chunkLimit);
	if (count > 255) return jpeg;
	const out = allocateBytes(jpeg.length + count * 18 + icc.length), view = dataView(out);
	out.set(jpeg.subarray(0, 2));
	let dst = 2, src = 0;
	for (let i = 1; i <= count; i++) {
		const len = Math.min(chunkLimit, icc.length - src);
		view.setUint16(dst, 0xffe2);
		view.setUint16(dst + 2, 16 + len);
		putASCII(out, dst + 4, "ICC_PROFILE\0");
		out[dst + 16] = i;
		out[dst + 17] = count;
		out.set(icc.subarray(src, src + len), dst + 18);
		src += len;
		dst += 18 + len;
	}
	out.set(jpeg.subarray(2), dst);
	return out;
}

function cmykToRgba(rgba: Uint8Array): void {
	for (let i = 0; i < rgba.length; i += 4) {
		const k = rgba[i + 3];
		rgba[i] = Math.round(rgba[i] * k / 255);
		rgba[i + 1] = Math.round(rgba[i + 1] * k / 255);
		rgba[i + 2] = Math.round(rgba[i + 2] * k / 255);
		rgba[i + 3] = 255;
	}
}

/** TurboJPEG's stock scan limit is 500. Bun caps the scan count at 100. */
function guardJpegScans(bytes: Uint8Array): void {
	let offset = 2, scans = 0;
	while (offset < bytes.length) {
		const first = bytes.indexOf(255, offset);
		if (first < 0) return;
		offset = first + 1;
		while (bytes[offset] === 255) offset++;
		const marker = bytes[offset++];
		if (marker === 0xd9) return;
		if (marker === 0 || marker === 1 || (marker >= 0xd0 && marker <= 0xd8)) continue;
		if (offset + 2 > bytes.length) return;
		const length = bytes[offset] * 256 + bytes[offset + 1];
		if (length < 2 || offset + length > bytes.length) return;
		if (marker === 0xda && ++scans > 100) throw imageError("ERR_IMAGE_DECODE_FAILED");
		offset += length;
	}
}

function checkCompletedWarning(rgba: Uint8Array, cmyk: boolean): void {
	// Stock TurboJPEG lacks Bun's completion flag. Opaque RGBA output reveals whether
	// a warning ended decoding before it filled the destination.
	if (!cmyk) for (let i = 3; i < rgba.length; i += 4) if (rgba[i] !== 255) throw imageError("ERR_IMAGE_DECODE_FAILED");
}

type ScaleHint = { width: number; height: number };
function readJpeg(input: Uint8Array, maxPixels: number, pixels: false): [number, number] | null;
function readJpeg(input: Uint8Array, maxPixels: number, pixels: true, hint?: ScaleHint): Raster | null;
function readJpeg(input: Uint8Array, maxPixels: number, pixels: boolean, hint?: ScaleHint): Raster | [number, number] | null {
	const lib = jpegLibrary();
	if (!lib) return null;
	const { api } = lib;
	if (lib.version === 3 && "tj3Init" in api) {
		const handle = api.tj3Init(1);
		if (handle === null) throw imageError("ERR_OUT_OF_MEMORY");
		try {
			if (api.tj3DecompressHeader(handle, input, input.length) !== 0 && api.tj3GetErrorCode(handle) !== 0) throw imageError("ERR_IMAGE_DECODE_FAILED");
			let width = api.tj3Get(handle, JPEG_WIDTH), height = api.tj3Get(handle, JPEG_HEIGHT);
			guardPixels(width, height, maxPixels);
			if (!pixels) return [width, height];
			const color = api.tj3Get(handle, COLORSPACE), cmyk = color === CS_CMYK || color === CS_YCCK;
			api.tj3Set(handle, SCAN_LIMIT, 1);
			api.tj3Set(handle, MAX_PIXELS, Math.min(0x7fffffff, width * height));
			if (hint && hint.width <= width && hint.height <= height) {
				for (let m = 1; m < 8; m++) {
					const w = Math.ceil(width * m / 8), h = Math.ceil(height * m / 8);
					if (w < hint.width || h < hint.height) continue;
					// TurboJPEG stores the M/8 factors in reduced form.
					const denominator = m === 4 ? 2 : (m & 1) === 0 ? 4 : 8;
					if (api.tj3SetScalingFactor(handle, denominator * 0x100000000 + m * denominator / 8) === 0) {
						width = w; height = h; break;
					}
				}
			}
			const rgba = allocateBytes(width * height * 4);
			if (api.tj3Decompress8(handle, input, input.length, rgba, width * 4, cmyk ? CMYK : RGBA) !== 0) {
				if (api.tj3GetErrorCode(handle) !== 0) throw imageError("ERR_IMAGE_DECODE_FAILED");
				checkCompletedWarning(rgba, cmyk);
			}
			if (cmyk) cmykToRgba(rgba);
			return { width, height, rgba, icc: cmyk ? undefined : jpegProfile(input) };
		} finally { api.tj3Destroy(handle); }
	}
	if (!("tjInitDecompress" in api)) return null;
	const handle = api.tjInitDecompress();
	if (handle === null) throw imageError("ERR_OUT_OF_MEMORY");
	try {
		const result = new Int32Array(4);
		if (api.tjDecompressHeader3(handle, input, input.length, result, result.subarray(1), result.subarray(2), result.subarray(3)) !== 0 && api.tjGetErrorCode(handle) !== 0) throw imageError("ERR_IMAGE_DECODE_FAILED");
		const width = result[0], height = result[1];
		guardPixels(width, height, maxPixels);
		if (!pixels) return [width, height];
		const rgba = allocateBytes(width * height * 4), cmyk = result[3] === CS_CMYK || result[3] === CS_YCCK;
		if (api.tjDecompress2(handle, input, input.length, rgba, width, width * 4, height, cmyk ? CMYK : RGBA, 32768) !== 0) {
			if (api.tjGetErrorCode(handle) !== 0) throw imageError("ERR_IMAGE_DECODE_FAILED");
			checkCompletedWarning(rgba, cmyk);
		}
		if (cmyk) cmykToRgba(rgba);
		return { width, height, rgba, icc: cmyk ? undefined : jpegProfile(input) };
	} finally { api.tjDestroy(handle); }
}

export function jpegSize(input: Uint8Array, maxPixels: number): [number, number] | null {
	return readJpeg(input, maxPixels, false);
}

export function decodeJpeg(input: Uint8Array, maxPixels: number, hint?: ScaleHint): Raster | null {
	guardJpegScans(input);
	return readJpeg(input, maxPixels, true, hint);
}

export function encodeJpeg({ rgba, width, height, icc }: Raster, { quality, progressive }: Encoding): Uint8Array | null {
	const lib = jpegLibrary();
	if (!lib) return null;
	const output = new Uint8Array(16), outView = dataView(output);
	const size = output.subarray(8);
	if (lib.version === 3) {
		const { api } = lib;
		const handle = api.tj3Init(0);
		if (handle === null) throw imageError("ERR_OUT_OF_MEMORY");
		try {
			api.tj3Set(handle, QUALITY, quality);
			api.tj3Set(handle, SUBSAMPLING, YUV_420);
			if (progressive) api.tj3Set(handle, PROGRESSIVE, 1);
			if (icc?.length) api.tj3SetICCProfile(handle, icc, icc.length);
			const result = api.tj3Compress8(handle, rgba, width, 0, height, RGBA, output, size);
			const pointer = Number(outView.getBigUint64(0, true));
			if (!pointer || result !== 0) throw imageError("ERR_IMAGE_ENCODE_FAILED");
			return foreignBytes(pointer, Number(outView.getBigUint64(8, true))).slice();
		} finally {
			const pointer = Number(outView.getBigUint64(0, true));
			if (pointer) api.tj3Free(pointer);
			api.tj3Destroy(handle);
		}
	}
	const { api } = lib;
	const handle = api.tjInitCompress();
	if (handle === null) throw imageError("ERR_OUT_OF_MEMORY");
	try {
		const result = api.tjCompress2(handle, rgba, width, 0, height, RGBA, output, size, YUV_420, quality, progressive ? 16384 : 0);
		const pointer = Number(outView.getBigUint64(0, true));
		if (!pointer || result !== 0) throw imageError("ERR_IMAGE_ENCODE_FAILED");
		const bytes = foreignBytes(pointer, Number(outView.getBigUint64(8, true)));
		return icc?.length ? withJpegProfile(bytes, icc) : bytes.slice();
	} finally {
		const pointer = Number(outView.getBigUint64(0, true));
		if (pointer) api.tjFree(pointer);
		api.tjDestroy(handle);
	}
}

type WebP = {
	WebPGetInfo(input: Uint8Array, length: number, w: Int32Array, h: Int32Array): number;
	WebPDecodeRGBAInto(input: Uint8Array, length: number, pixels: Uint8Array, outLength: number, stride: number): Pointer;
	WebPEncodeRGBA(pixels: Uint8Array, width: number, height: number, stride: number, quality: number, output: Uint8Array): number;
	WebPEncodeLosslessRGBA(pixels: Uint8Array, width: number, height: number, stride: number, output: Uint8Array): number;
	WebPFree(pointer: number): void;
};
let webp: NativeLibrary<WebP> | null | undefined;

function webpLibrary(): WebP | undefined {
	if (webp === undefined) webp = loadImageLibrary<WebP>(codecPaths("webp", "webp", 7, 6), {
		WebPGetInfo: symbol("i32", "ptr", "u64_fast", "ptr", "ptr"),
		WebPDecodeRGBAInto: symbol("ptr", "ptr", "u64_fast", "ptr", "u64_fast", "i32"),
		WebPEncodeRGBA: symbol("u64_fast", "ptr", "i32", "i32", "i32", "f32", "ptr"),
		WebPEncodeLosslessRGBA: symbol("u64_fast", "ptr", "i32", "i32", "i32", "ptr"),
		WebPFree: symbol("void", "ptr"),
	});
	return webp?.symbols;
}

export function webpSize(input: Uint8Array): [number, number] | null {
	const api = webpLibrary();
	if (!api) return null;
	const dims = new Int32Array(2);
	if (!api.WebPGetInfo(input, input.length, dims, dims.subarray(1))) throw imageError("ERR_IMAGE_DECODE_FAILED");
	return [dims[0], dims[1]];
}

function webpChunk(input: Uint8Array, type: string): Uint8Array | undefined {
	const view = dataView(input);
	const end = Math.min(input.length, view.getUint32(4, true) + 8);
	for (let p = 12; p + 8 <= end;) {
		const length = view.getUint32(p + 4, true), start = p + 8;
		if (start + length > end) break;
		if (matches(input, p, type)) return input.subarray(start, start + length);
		p = start + length + (length & 1);
	}
	return undefined;
}

export function decodeWebp(bytes: Uint8Array, maxPixels: number): Raster | null {
	const dims = webpSize(bytes);
	const api = webpLibrary();
	if (!dims || !api) return null;
	const [width, height] = dims;
	guardPixels(width, height, maxPixels);
	const rgba = allocateBytes(width * height * 4);
	if (api.WebPDecodeRGBAInto(bytes, bytes.length, rgba, rgba.length, width * 4) === null) throw imageError("ERR_IMAGE_DECODE_FAILED");
	const icc = bytes.length > 20 && (bytes[20] & 32) !== 0 && matches(bytes, 12, "VP8X") ? webpChunk(bytes, "ICCP") : undefined;
	return { width, height, rgba, icc };
}

function withWebpProfile(webp: Uint8Array, { icc, width, height }: Raster): Uint8Array {
	if (!icc?.length) return webp.slice();
	const extended = matches(webp, 12, "VP8X"), start = extended ? 30 : 12;
	const payload = webp.subarray(start);
	const padded = icc.length + (icc.length & 1);
	const out = allocateBytes(38 + padded + payload.length), view = dataView(out);
	putASCII(out, 0, "RIFF");
	view.setUint32(4, out.length - 8, true);
	putASCII(out, 8, "WEBPVP8X");
	view.setUint32(16, 10, true);
	const alpha = matches(webp, 12, "VP8L") && (webp[24] & 16) !== 0 ? 16 : 0;
	out[20] = 32 | (extended ? webp[20] : alpha);
	view.setUint32(24, width - 1, true);
	view.setUint16(27, (height - 1) & 65535, true);
	out[29] = (height - 1) >>> 16;
	putASCII(out, 30, "ICCP");
	view.setUint32(34, icc.length, true);
	out.set(icc, 38);
	out.set(payload, 38 + padded);
	return out;
}

export function encodeWebp(image: Raster, { quality, lossless }: Encoding): Uint8Array | null {
	const api = webpLibrary();
	if (!api) return null;
	const { width, height, rgba } = image;
	const output = new Uint8Array(8);
	const length = lossless ? api.WebPEncodeLosslessRGBA(rgba, width, height, width * 4, output) : api.WebPEncodeRGBA(rgba, width, height, width * 4, quality, output);
	const pointer = Number(dataView(output).getBigUint64(0, true));
	if (!pointer) throw imageError("ERR_IMAGE_ENCODE_FAILED");
	try {
		if (length === 0) throw imageError("ERR_IMAGE_ENCODE_FAILED");
		return withWebpProfile(foreignBytes(pointer, length), image);
	} finally { api.WebPFree(pointer); }
}
