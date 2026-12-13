import { Buffer } from "node:buffer";
import { type Stats, closeSync, constants, fstatSync, openSync, readSync } from "node:fs";
import { statsOf } from "internal:node/fs";
import { ENODEV } from "py:errno";
import { blobBytes, blobBytesSync, blobInternal, createBlob, type Blob, type BlobInternal } from "internal:blob";
import { describeReceived, invalidArguments, invalidArgValue, systemError } from "internal:bun/errors";
import { write as writeFile } from "internal:bun/files";
import { decodeJpeg, decodeWebp, encodeJpeg, encodeWebp, jpegSize, webpSize } from "internal:bun/image-codecs";
import { clipboardChangeCount, clipboardImage, darwinSize, decodeDarwin, encodeDarwin, hasClipboardImage, scaleDarwin } from "internal:bun/image-darwin";
import { allocateBytes, DEFAULT_MAX_PIXELS, encodeDefaults, guardPixels, imageError, jpegOrientation, sniff, MAX_INPUT_FILE_BYTES, type Backend, type Encoding, type Format, type Metadata, type OutputFormat, type Raster } from "internal:bun/image-format";
import { bmpSize, decodeBmp, decodeGif, gifSize } from "internal:bun/image-legacy";
import { placeholderRaster } from "internal:bun/image-placeholder";
import { decodePng, encodePng, pngSize } from "internal:bun/image-png";
import { filters, modulate, orient, resizeRaster, resizeSize, rotateRaster, type Modulate, type Resize } from "internal:bun/image-raster";
import { codedError, uvException } from "internal:errors";
import type * as FetchBody from "internal:fetch/body";
import * as natives from "internal:modules";
import { submit } from "internal:fs";
import { imageSystemBackend } from "internal:runtime";
import { redefineInOrder, setName } from "internal:webstreams/util";
import { submitWork } from "internal:worker-pool";
import { ObjectDefineProperty, ObjectGetOwnPropertyDescriptor } from "internal:primordials";

const INPUT_DESCRIPTION = "Image() input must be a path string, data: URL, ArrayBuffer, TypedArray or Blob";
const READ_FLAGS = constants.O_RDONLY | (constants.O_NONBLOCK ?? 0);
const FIT: ("fill" | "inside")[] = ["fill", "inside"];
const BACKENDS: Backend[] = ["system", "bun"];
function currentBackend(): Backend {
	return imageSystemBackend(undefined) ? "system" : "bun";
}

// Keep the original JS view, including its bounds, until a terminal takes a snapshot.
type Source = { path: string } | { blob: BlobInternal } | { owned: Uint8Array } | { buffer: ArrayBuffer | ArrayBufferView };
type Pipeline = { output?: Encoding; resize?: Resize; modulate?: Modulate; rotate: number; flip: boolean; flop: boolean };
type ImageState = { source: Source; pipeline: Pipeline; maxPixels: number; autoOrient: boolean; width: number; height: number; pendingBlob?: Promise<Uint8Array> };
type Encoded = { bytes: Uint8Array; format: OutputFormat; width: number; height: number };

let imageStateOf: (value: unknown) => ImageState | undefined;
const emptyBytes = new Uint8Array(0);

function objectOptions(value: unknown): value is object {
	return value !== null && (typeof value === "object" || typeof value === "function");
}

function getState(value: unknown): ImageState {
	const state = imageStateOf(value);
	if (!state) throw codedError("ERR_INVALID_THIS", `Expected this to be instanceof Image, but received ${describeReceived(value)}`, TypeError);
	return state;
}

function clampInt(value: number, low: number, high: number): number {
	return Number.isNaN(value) ? low : Math.trunc(Math.max(low, Math.min(high, value)));
}

function enumOption<T extends string>(value: unknown, name: string, allowed: T[]): T {
	if (typeof value !== "string") throw invalidArguments(`${name} must be a string`);
	for (const variant of allowed) if (value === variant) return variant;
	const list = allowed.slice(0, -1).map((variant) => `'${variant}'`).join(", ");
	throw invalidArguments(`${name} must be one of ${list} or '${allowed[allowed.length - 1]}'`);
}

function sourceOf(input: unknown): Source {
	if (input === null || input === undefined) throw invalidArguments("Image() expects a path, ArrayBuffer, TypedArray, Blob or data: URL");
	if (typeof input === "string") {
		if (!input.startsWith("data:")) {
			if (input.includes("\0")) throw invalidArgValue(`The argument 'path' must be a string, Uint8Array, or URL without null bytes. Received ${JSON.stringify(input)}`);
			return { path: input };
		}
		const comma = input.indexOf(",");
		if (comma < 0) throw invalidArguments("Image(): malformed data: URL (no comma)");
		if (!input.slice(5, comma).includes(";base64")) throw invalidArguments("Image(): only base64 data: URLs are supported");
		const data = input.slice(comma + 1);
		if (/[^A-Za-z0-9+/=\r\n]/.test(data)) throw invalidArguments("Image(): invalid base64 in data: URL");
		return { owned: Buffer.from(data, "base64") };
	}
	if (ArrayBuffer.isView(input) || input instanceof ArrayBuffer || (typeof SharedArrayBuffer === "function" && input instanceof SharedArrayBuffer)) {
		const underlying = ArrayBuffer.isView(input) ? input.buffer : input;
		if (!(underlying instanceof ArrayBuffer) || underlying.resizable) throw invalidArguments("Image(): resizable / shared ArrayBuffer is not supported; pass a fixed-length view (e.g. buf.slice())");
		if (ArrayBuffer.isView(input) || input instanceof ArrayBuffer) return { buffer: input };
	}
	const blob = blobInternal(input);
	if (blob && blob.parts.length > 0) {
		const memory = blobBytesSync(blob);
		return memory !== null ? { owned: memory } : { blob };
	}
	throw invalidArguments(INPUT_DESCRIPTION);
}

function viewOf(input: ArrayBuffer | ArrayBufferView): Uint8Array {
	if (input instanceof ArrayBuffer) return input.detached ? emptyBytes : new Uint8Array(input);
	const underlying = input.buffer;
	if (underlying instanceof ArrayBuffer && underlying.detached) return emptyBytes;
	return new Uint8Array(underlying, input.byteOffset, input.byteLength);
}

function fileLength(stat: Stats, path: string, start: number, length: number): number {
	if (!stat.isFile()) throw systemError(ENODEV, "read", path);
	const bytes = Math.min(Math.max(0, stat.size - start), length);
	if (bytes > MAX_INPUT_FILE_BYTES) throw imageError("ERR_IMAGE_TOO_MANY_PIXELS");
	return bytes;
}

async function readPath(path: string, start: number, length: number): Promise<Uint8Array> {
	const fd: number = await submit("open", path, READ_FLAGS, 0).catch((err: unknown) => uvException(err, "open", path));
	try {
		const stat = await submit("stat", fd, true).catch((err: unknown) => uvException(err, "fstat", path));
		const count = fileLength(statsOf(stat, false), path, start, length);
		return new Uint8Array(await submit("readRange", fd, start, count).catch((err: unknown) => uvException(err, "read", path)));
	} finally { await submit("close", fd); }
}

function readPathSync(path: string, start: number, length: number): Uint8Array {
	const fd = openSync(path, READ_FLAGS);
	try {
		const count = fileLength(fstatSync(fd), path, start, length);
		const bytes = allocateBytes(count);
		let offset = 0;
		while (offset < count) {
			const part = readSync(fd, bytes, offset, Math.min(262144, count - offset), start + offset);
			if (part === 0) return bytes.subarray(0, offset);
			offset += part;
		}
		return bytes;
	} finally { closeSync(fd); }
}

function blobFile(blob: BlobInternal) {
	if (blob.parts.length !== 1) return undefined;
	const part = blob.parts[0], reference = part.store.reference;
	return reference && "path" in reference ? { path: reference.path, offset: part.offset, length: part.length } : undefined;
}

function loadSource(state: ImageState): Uint8Array | Promise<Uint8Array> {
	const { source } = state;
	if ("owned" in source) return source.owned;
	if ("buffer" in source) return viewOf(source.buffer);
	if ("path" in source) return readPath(source.path, 0, Infinity);
	return state.pendingBlob ??= (async () => {
		try {
			const file = blobFile(source.blob), part = source.blob.parts[0];
			const bytes = file ? await readPath(file.path, file.offset, file.length)
				: source.blob.parts.length === 1 && part.store.kind === "file" ? await part.store.read(part.offset, Math.min(part.length, MAX_INPUT_FILE_BYTES + 1))
					: await blobBytes(source.blob);
			if (bytes.length > MAX_INPUT_FILE_BYTES) throw imageError("ERR_IMAGE_TOO_MANY_PIXELS");
			state.source = { owned: bytes };
			return bytes;
		} finally { state.pendingBlob = undefined; }
	})();
}

function systemUnsupported(): never {
	throw imageError("ERR_IMAGE_FORMAT_UNSUPPORTED");
}

function dimensions(bytes: Uint8Array, format: Format, mode: Backend, limit: number): [number, number] {
	switch (format) {
		case "png": return pngSize(bytes);
		case "jpeg": return jpegSize(bytes, limit) ?? darwinSize(bytes) ?? systemUnsupported();
		case "webp": return webpSize(bytes) ?? darwinSize(bytes) ?? systemUnsupported();
		case "gif": return gifSize(bytes);
		case "bmp": return bmpSize(bytes);
		default: return (mode === "system" ? darwinSize(bytes) : null) ?? systemUnsupported();
	}
}

function decode(bytes: Uint8Array, format: Format, mode: Backend, max: number, hint: { width: number; height: number } | undefined): Raster {
	switch (format) {
		case "png": return decodePng(bytes, max);
		case "jpeg": return decodeJpeg(bytes, max, hint) ?? decodeDarwin(bytes, max) ?? systemUnsupported();
		case "webp": return decodeWebp(bytes, max) ?? decodeDarwin(bytes, max) ?? systemUnsupported();
		case "bmp": return (mode === "system" ? decodeDarwin(bytes, max) : null) ?? decodeBmp(bytes, max);
		case "gif": {
			const image = mode === "system" ? decodeDarwin(bytes, max) : null;
			if (!image) return decodeGif(bytes, max);
			const { rgba } = image;
			for (let i = 0; i < rgba.length; i += 4) if (rgba[i + 3] === 0) { rgba[i] = 0; rgba[i + 1] = 0; rgba[i + 2] = 0; }
			return image;
		}
		default: return (mode === "system" ? decodeDarwin(bytes, max) : null) ?? systemUnsupported();
	}
}

function encode(image: Raster, options: Encoding, mode: Backend): Uint8Array {
	switch (options.format) {
		case "png": return encodePng(image, options);
		case "jpeg": return encodeJpeg(image, options) ?? encodeDarwin(image, options) ?? systemUnsupported();
		case "webp": return encodeWebp(image, options) ?? (!options.lossless ? encodeDarwin(image, options) : null) ?? systemUnsupported();
		default: return (mode === "system" ? encodeDarwin(image, options) : null) ?? systemUnsupported();
	}
}

function render(bytes: Uint8Array, pipeline: Pipeline, mode: Backend, maxPixels: number, autoOrient: boolean, thumbnail: boolean): Encoded {
	const format = sniff(bytes);
	const orientation = autoOrient && format === "jpeg" ? jpegOrientation(bytes) : 1;
	const r = thumbnail ? undefined : pipeline.resize;
	const swapped = (orientation >= 5) !== (pipeline.rotate === 90 || pipeline.rotate === 270);
	const hint = r ? { width: swapped ? (r.height || r.width) : r.width, height: swapped ? r.width : (r.height || r.width) } : undefined;
	let raster = orient(decode(bytes, format, mode, maxPixels, hint), orientation);
	if (thumbnail) {
		raster = placeholderRaster(raster);
		return { width: raster.width, height: raster.height, bytes: encodePng(raster, { ...encodeDefaults, format: "png" }), format: "png" };
	}
	raster = rotateRaster(raster, pipeline.rotate, pipeline.flip, pipeline.flop);
	if (r) {
		const [width, height] = resizeSize(r, raster.width, raster.height);
		guardPixels(width, height, maxPixels);
		guardPixels(width, raster.height, maxPixels);
		if (width !== raster.width || height !== raster.height) {
			raster = (mode === "system" && r.filter === "lanczos3" ? scaleDarwin(raster, width, height) : null) ?? resizeRaster(raster, width, height, r.filter);
		}
	}
	if (pipeline.modulate) modulate(raster.rgba, pipeline.modulate);
	const output = pipeline.output ?? { ...encodeDefaults, format: format === "bmp" || format === "tiff" || format === "gif" ? "png" : format };
	return { width: raster.width, height: raster.height, bytes: encode(raster, output, mode), format: output.format };
}

function extension(path: string): OutputFormat | undefined {
	const dot = path.lastIndexOf(".");
	if (dot < 0) return undefined;
	const ext = path.slice(dot + 1).toLowerCase();
	if (ext === "jpg" || ext === "jpeg") return "jpeg";
	if (ext === "heif" || ext === "heic") return "heic";
	if (ext === "png" || ext === "webp" || ext === "avif") return ext;
	return undefined;
}

async function encoded(state: ImageState, output?: OutputFormat, thumbnail = false): Promise<Encoded> {
	const pipeline = !state.pipeline.output && output ? { ...state.pipeline, output: { ...encodeDefaults, format: output } } : state.pipeline;
	const { maxPixels, autoOrient } = state;
	const mode = currentBackend();
	const borrowed = "buffer" in state.source;
	const loaded = loadSource(state);
	let bytes = loaded instanceof Uint8Array ? loaded : await loaded;
	if (borrowed) {
		if (bytes.length === 0) throw imageError("ERR_INVALID_STATE");
		// A guest may mutate a fixed view while the native decoder runs. A snapshot prevents a
		// changed JPEG header from making the decoder write outside its destination canvas.
		bytes = new Uint8Array(bytes);
	}
	const result = await submitWork(() => render(bytes, pipeline, mode, maxPixels, autoOrient, thumbnail));
	state.width = result.width;
	state.height = result.height;
	return result;
}

function updateEncoding(state: ImageState, format: OutputFormat, options: unknown): void {
	const value: Encoding = { ...(state.pipeline.output ?? encodeDefaults), format };
	if (objectOptions(options)) {
		const quality = Reflect.get(options, "quality");
		if (typeof quality === "number") value.quality = clampInt(quality, 1, 100);
		const lossless = Reflect.get(options, "lossless");
		if (lossless !== undefined) value.lossless = Boolean(lossless);
		const level = Reflect.get(options, "compressionLevel");
		if (typeof level === "number") value.compressionLevel = clampInt(level, 0, 9);
		const palette = Reflect.get(options, "palette");
		if (palette !== undefined) value.palette = Boolean(palette);
		const colors = Reflect.get(options, "colors");
		if (typeof colors === "number") value.colors = clampInt(colors, 2, 256);
		const dither = Reflect.get(options, "dither");
		if (dither !== undefined) value.dither = Boolean(dither);
		const progressive = Reflect.get(options, "progressive");
		if (progressive !== undefined) value.progressive = Boolean(progressive);
	}
	state.pipeline = { ...state.pipeline, output: value };
}

function probe(state: ImageState, bytes: Uint8Array, mode: Backend): Metadata {
	const format = sniff(bytes);
	let [width, height] = dimensions(bytes, format, mode, state.maxPixels);
	guardPixels(width, height, state.maxPixels);
	if (format === "jpeg" && state.autoOrient && jpegOrientation(bytes) >= 5) [width, height] = [height, width];
	state.width = width;
	state.height = height;
	return { width, height, format };
}

function nodeBuffer(bytes: Uint8Array): Buffer {
	return Buffer.from(bytes.buffer, bytes.byteOffset, bytes.byteLength);
}

function dataURL({ bytes, format }: Encoded): string {
	return `data:image/${format};base64,${nodeBuffer(bytes).toString("base64")}`;
}

export const Image = new Proxy(class Image {
	#state: ImageState;

	static {
		imageStateOf = (value) => objectOptions(value) && #state in value ? value.#state : undefined;
	}

	constructor(input: unknown = undefined, options?: unknown) {
		const source = sourceOf(input);
		let maxPixels = DEFAULT_MAX_PIXELS, autoOrient = true;
		if (objectOptions(options)) {
			const max = Reflect.get(options, "maxPixels");
			if (typeof max === "number") maxPixels = clampInt(max, 0, 1e15);
			const orientation = Reflect.get(options, "autoOrient");
			if (orientation !== undefined) autoOrient = Boolean(orientation);
		}
		this.#state = { source, maxPixels, autoOrient, pipeline: { rotate: 0, flip: false, flop: false }, width: -1, height: -1 };
		// An image is a Fetch body once one exists: registering then spares loading the Fetch
		// internals with `Bun`.
		if (!bodyEncoderRegistered) {
			bodyEncoderRegistered = true;
			(natives.builtin("internal:fetch/body") as typeof FetchBody.default).registerImageBodyEncoder(encodeImageBody);
		}
	}

	static get backend(): Backend { return currentBackend(); }
	static set backend(value: unknown) { imageSystemBackend(enumOption(value, "Bun.Image.backend", BACKENDS) === "system"); }
	static clipboardChangeCount(): number { return clipboardChangeCount(); }
	static fromClipboard(): Image | null {
		const bytes = clipboardImage();
		if (!bytes) return null;
		const image = new Image(bytes);
		getState(image).source = { owned: bytes };
		return image;
	}
	static hasClipboardImage(): boolean { return hasClipboardImage(); }

	get width(): number { return getState(this).width; }
	get height(): number { return getState(this).height; }

	resize(width: unknown, height?: unknown, options: unknown = undefined): this {
		const state = getState(this);
		if (typeof width !== "number") throw invalidArguments("resize(width, height?, options?)");
		const r: Resize = { width: clampInt(width, 1, 0x3ffff), height: typeof height === "number" ? clampInt(height, 0, 0x3ffff) : 0, filter: "lanczos3", fit: "fill", withoutEnlargement: false };
		if (objectOptions(options)) {
			const filter = Reflect.get(options, "filter");
			if (filter !== undefined && filter !== null) r.filter = enumOption(filter, "filter", filters);
			const fit = Reflect.get(options, "fit");
			if (fit !== undefined && fit !== null) r.fit = enumOption(fit, "fit", FIT);
			r.withoutEnlargement = Boolean(Reflect.get(options, "withoutEnlargement"));
		}
		state.pipeline = { ...state.pipeline, resize: r };
		return this;
	}

	rotate(degrees: unknown): this {
		const state = getState(this);
		if (typeof degrees !== "number") throw invalidArguments("rotate(degrees) expects 90, 180 or 270");
		const rotate = (clampInt(degrees, -1e15, 1e15) % 360 + 360) % 360;
		if (rotate % 90 !== 0) throw invalidArguments("rotate: only multiples of 90 are supported");
		state.pipeline = { ...state.pipeline, rotate };
		return this;
	}

	flip(): this { const state = getState(this); state.pipeline = { ...state.pipeline, flip: true }; return this; }
	flop(): this { const state = getState(this); state.pipeline = { ...state.pipeline, flop: true }; return this; }

	modulate(options?: unknown): this {
		const state = getState(this);
		const modulation = { ...(state.pipeline.modulate ?? { brightness: 1, saturation: 1 }) };
		if (objectOptions(options)) {
			const brightness = Reflect.get(options, "brightness");
			if (typeof brightness === "number") modulation.brightness = Number.isFinite(brightness) ? Math.fround(Math.max(0, Math.min(1e4, brightness))) : 1;
			const saturation = Reflect.get(options, "saturation");
			if (typeof saturation === "number") modulation.saturation = Number.isFinite(saturation) ? Math.fround(Math.max(0, Math.min(1e4, saturation))) : 1;
		}
		state.pipeline = { ...state.pipeline, modulate: modulation };
		return this;
	}

	jpeg(options?: unknown): this { updateEncoding(getState(this), "jpeg", options); return this; }
	png(options?: unknown): this { updateEncoding(getState(this), "png", options); return this; }
	webp(options?: unknown): this { updateEncoding(getState(this), "webp", options); return this; }
	heic(options?: unknown): this { updateEncoding(getState(this), "heic", options); return this; }
	avif(options?: unknown): this { updateEncoding(getState(this), "avif", options); return this; }

	metadata(): Promise<Metadata> {
		const state = getState(this), mode = currentBackend();
		try {
			const input = loadSource(state);
			return input instanceof Uint8Array ? Promise.resolve(probe(state, input, mode)) : input.then((bytes) => probe(state, bytes, mode));
		} catch (error) { return Promise.reject(error); }
	}

	bytes(): Promise<Uint8Array> { return encoded(getState(this)).then(({ bytes }) => bytes); }
	buffer(): Promise<Buffer> { return encoded(getState(this)).then(({ bytes }) => nodeBuffer(bytes)); }
	toBuffer(): Promise<Buffer> { return encoded(getState(this)).then(({ bytes }) => nodeBuffer(bytes)); }
	blob(): Promise<Blob> { return encoded(getState(this)).then(({ bytes, format }) => createBlob(bytes, `image/${format}`)); }
	toBase64(): Promise<string> { return encoded(getState(this)).then(({ bytes }) => nodeBuffer(bytes).toString("base64")); }
	dataurl(): Promise<string> { return encoded(getState(this)).then(dataURL); }

	placeholder(kind: unknown = undefined): Promise<string> {
		const state = getState(this);
		if (kind !== undefined && kind !== null && String(kind) !== "dataurl") throw invalidArguments('Image.placeholder(): only "dataurl" is supported');
		return encoded(state, undefined, true).then(dataURL);
	}

	write(destination: unknown): Promise<number> {
		const state = getState(this);
		if (destination === null || destination === undefined) throw invalidArguments("Image.write(dest): expected a path, Bun.file, Bun.s3 or fd");
		return encoded(state, typeof destination === "string" ? extension(destination) : undefined).then(({ bytes }) => writeFile(destination, bytes));
	}
}, {
	apply() { throw codedError("ERR_ILLEGAL_CONSTRUCTOR", "Image constructor cannot be invoked without 'new'", TypeError); },
});

ObjectDefineProperty(Image.prototype, "constructor", { value: Image });
const imageMembers = ["avif", "blob", "buffer", "bytes", "dataurl", "flip", "flop", "heic", "height", "jpeg", "metadata", "modulate", "placeholder", "png", "resize", "rotate", "toBase64", "toBuffer", "webp", "width", "write"];
function publicDescriptor(descriptor: PropertyDescriptor): void {
	descriptor.enumerable = true;
	descriptor.configurable = false;
}
redefineInOrder(Image.prototype, imageMembers, publicDescriptor);
redefineInOrder(Image.prototype, ["constructor"], () => {});
ObjectDefineProperty(Image.prototype, Symbol.toStringTag, { value: "Image", configurable: true });
const modeDescriptor = ObjectGetOwnPropertyDescriptor(Image, "backend");
if (modeDescriptor?.get && modeDescriptor.set) { setName(modeDescriptor.get, "backend"); setName(modeDescriptor.set, "backend"); }
redefineInOrder(Image, ["backend", "clipboardChangeCount", "fromClipboard", "hasClipboardImage"], publicDescriptor);

let bodyEncoderRegistered = false;

/** The bytes and type of an `Image` used as a Fetch body, rendered now; `undefined` for other values. */
function encodeImageBody(value: unknown): { bytes: Uint8Array; type: string } | undefined {
	const state = imageStateOf(value);
	if (!state) return undefined;
	try {
		const { source } = state;
		let bytes: Uint8Array;
		if ("owned" in source) bytes = source.owned;
		else if ("buffer" in source) {
			bytes = viewOf(source.buffer);
			if (bytes.length === 0) throw imageError("ERR_INVALID_STATE");
		} else if ("path" in source) bytes = readPathSync(source.path, 0, Infinity);
		else {
			const file = blobFile(source.blob);
			if (!file) throw new Error("Image: fd/S3-backed Bun.file as a Response body — pass `await file.bytes()` or a path string");
			bytes = readPathSync(file.path, file.offset, file.length);
		}
		const output = render(bytes, state.pipeline, currentBackend(), state.maxPixels, state.autoOrient, false);
		state.width = output.width;
		state.height = output.height;
		return { bytes: output.bytes, type: `image/${output.format}` };
	} catch (error) {
		if (error instanceof Error && "code" in error && typeof error.code === "string" && (error.code.startsWith("ERR_IMAGE_") || error.code === "ERR_OUT_OF_MEMORY" || error.code === "ERR_INVALID_STATE")) throw new Error(error.message);
		throw error;
	}
}
