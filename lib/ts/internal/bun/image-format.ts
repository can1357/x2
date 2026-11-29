import { codedError } from "internal:errors";

export type OutputFormat = "jpeg" | "png" | "webp" | "heic" | "avif";
export type Format = OutputFormat | "bmp" | "tiff" | "gif";
export type Backend = "bun" | "system";
export type Metadata = { width: number; height: number; format: Format };
export type Raster = { width: number; height: number; rgba: Uint8Array; icc?: Uint8Array };
export type Encoding = {
	format: OutputFormat;
	quality: number;
	lossless: boolean;
	compressionLevel: number;
	palette: boolean;
	colors: number;
	dither: boolean;
	progressive: boolean;
};

export const encodeDefaults = { quality: 80, lossless: false, compressionLevel: -1, palette: false, colors: 256, dither: false, progressive: false };
export const DEFAULT_MAX_PIXELS = 0x3fff * 0x3fff;
export const MAX_INPUT_FILE_BYTES = 256 * 1024 * 1024;

const messages = {
	ERR_IMAGE_UNKNOWN_FORMAT: "Image: unrecognised format (expected JPEG, PNG, WebP, GIF, BMP, TIFF, HEIC or AVIF)",
	ERR_IMAGE_DECODE_FAILED: "Image: decode failed",
	ERR_IMAGE_ENCODE_FAILED: "Image: encode failed",
	ERR_IMAGE_TOO_MANY_PIXELS: "Image: input exceeds maxPixels limit",
	ERR_IMAGE_FORMAT_UNSUPPORTED: "Image: format not supported on this machine (HEIC/AVIF/TIFF require the OS codec; AVIF encode needs an AV1 encoder)",
	ERR_OUT_OF_MEMORY: "Image: out of memory",
	ERR_INVALID_STATE: "Image: source ArrayBuffer was detached",
};

export function imageError(code: keyof typeof messages): Error {
	return codedError(code, messages[code]);
}

export function guardPixels(width: number, height: number, maxPixels: number): void {
	if (width <= 0 || height <= 0 || width > 0x7fffffff || height > 0x7fffffff) throw imageError("ERR_IMAGE_DECODE_FAILED");
	if (width * height > maxPixels) throw imageError("ERR_IMAGE_TOO_MANY_PIXELS");
}

export function allocateBytes(length: number): Uint8Array {
	try { return new Uint8Array(length); }
	catch (error) {
		if (!(error instanceof RangeError)) throw error;
		throw imageError("ERR_OUT_OF_MEMORY");
	}
}

export function dataView(bytes: Uint8Array): DataView {
	return new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
}

export function matches(bytes: Uint8Array, offset: number, text: string): boolean {
	if (offset + text.length > bytes.length) return false;
	for (let i = 0; i < text.length; i++) if (bytes[offset + i] !== text.charCodeAt(i)) return false;
	return true;
}

export function putASCII(out: Uint8Array, offset: number, value: string): void {
	for (let i = 0; i < value.length; i++) out[offset + i] = value.charCodeAt(i);
}

export function sniff(bytes: Uint8Array): Format {
	if (matches(bytes, 0, "\xff\xd8\xff")) return "jpeg";
	if (matches(bytes, 0, "\x89PNG\r\n\x1a\n")) return "png";
	if (matches(bytes, 0, "RIFF") && matches(bytes, 8, "WEBP")) return "webp";
	if (matches(bytes, 0, "BM")) return "bmp";
	if (matches(bytes, 0, "II*\0") || matches(bytes, 0, "MM\0*")) return "tiff";
	if (matches(bytes, 0, "GIF87a") || matches(bytes, 0, "GIF89a")) return "gif";
	if (bytes.length >= 16 && matches(bytes, 4, "ftyp")) {
		const end = Math.min(bytes.length, Math.max(16, dataView(bytes).getUint32(0)));
		let miaf = false;
		for (let i = 8; i + 4 <= end; i += 4) {
			if (i === 12) continue;
			if (matches(bytes, i, "avif") || matches(bytes, i, "avis")) return "avif";
			if (matches(bytes, i, "heic") || matches(bytes, i, "heix") || matches(bytes, i, "hevc") || matches(bytes, i, "hevx")) return "heic";
			if (matches(bytes, i, "mif1") || matches(bytes, i, "msf1")) miaf = true;
		}
		if (miaf) return "heic";
	}
	throw imageError("ERR_IMAGE_UNKNOWN_FORMAT");
}

/** Pre-scan JPEG marker segments. Standalone markers have no payload. */
export function* jpegSegments(bytes: Uint8Array): Generator<{ marker: number; offset: number; length: number }> {
	for (let i = 2; i < bytes.length;) {
		if (bytes[i++] !== 255) continue;
		while (bytes[i] === 255) i++;
		const marker = bytes[i++];
		if (marker === 0xda || marker === 0xd9) return;
		if (marker === 0 || marker === 1 || (marker >= 0xd0 && marker <= 0xd8)) continue;
		if (i + 2 > bytes.length) return;
		const length = (bytes[i] << 8) + bytes[i + 1];
		if (length < 2 || i + length > bytes.length) return;
		yield { marker, offset: i + 2, length: length - 2 };
		i += length;
	}
}

export function jpegOrientation(bytes: Uint8Array): number {
	const view = dataView(bytes);
	for (const { marker, offset, length } of jpegSegments(bytes)) {
		if (marker !== 0xe1 || length < 14 || !matches(bytes, offset, "Exif\0\0")) continue;
		const tiff = offset + 6;
		const little = matches(bytes, tiff, "II");
		if ((!little && !matches(bytes, tiff, "MM")) || view.getUint16(tiff + 2, little) !== 42) return 1;
		const ifd = tiff + view.getUint32(tiff + 4, little);
		const end = offset + length;
		if (ifd + 2 > end) return 1;
		const count = Math.min(view.getUint16(ifd, little), Math.floor((end - ifd - 2) / 12));
		for (let p = ifd + 2, i = 0; i < count; i++, p += 12) {
			if (view.getUint16(p, little) === 0x112 && view.getUint16(p + 2, little) === 3 && view.getUint32(p + 4, little) === 1) {
				const orientation = view.getUint16(p + 8, little);
				return orientation >= 1 && orientation <= 8 ? orientation : 1;
			}
		}
		return 1;
	}
	return 1;
}
