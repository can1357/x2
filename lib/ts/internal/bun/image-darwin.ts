import { addressOf, foreignBytes, loadImageLibrary, readPointer, symbol, type Address, type NativeLibrary, type Pointer } from "internal:bun/image-ffi";
import { allocateBytes, dataView, guardPixels, imageError, jpegSegments, type Encoding, type OutputFormat, type Raster } from "internal:bun/image-format";

const CORE = "/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation";
const IMAGE = "/System/Library/Frameworks/ImageIO.framework/ImageIO";
const GRAPHICS = "/System/Library/Frameworks/CoreGraphics.framework/CoreGraphics";
const ACCELERATE = "/System/Library/Frameworks/Accelerate.framework/Accelerate";
const APPKIT = "/System/Library/Frameworks/AppKit.framework/AppKit";
const UTF8 = 0x08000100;
const NO_ALLOCATE = 512, EDGE_EXTEND = 8, DO_NOT_TILE = 16;
const ALPHA_LAST = 3, PREMULTIPLIED_ALPHA_LAST = 1;

type LibSystem = {
	dlopen(path: string, flags: number): Pointer;
	dlclose(handle: number): number;
	dlsym(handle: number, name: string): Pointer;
};
type ObjC = {
	objc_autoreleasePoolPush(): number;
	objc_autoreleasePoolPop(pool: number): void;
	objc_getClass(name: string): Pointer;
	sel_registerName(name: string): number;
	objc_msgSend(receiver: number, selector: number, argument: Pointer): number;
};
type CF = {
	CFRelease(value: number): void;
	CFDataCreateWithBytesNoCopy(allocator: Pointer, bytes: Uint8Array, size: number, deallocator: number): Pointer;
	CFDataCreateMutable(allocator: Pointer, capacity: number): Pointer;
	CFDataGetLength(data: number): number;
	CFDataGetBytePtr(data: number): Pointer;
	CFStringCreateWithCString(allocator: Pointer, string: string, encoding: number): Pointer;
	CFNumberCreate(allocator: Pointer, type: number, value: Float64Array): Pointer;
	CFDictionaryCreate(allocator: Pointer, keys: Address, values: Address, count: number, keysCallbacks: Pointer, valuesCallbacks: Pointer): Pointer;
};
type Graphics = {
	CGColorSpaceCreateDeviceRGB(): Pointer;
	CGColorSpaceRelease(space: number): void;
	CGImageGetWidth(image: number): number;
	CGImageGetHeight(image: number): number;
	CGImageGetAlphaInfo(image: number): number;
	CGImageGetDataProvider(image: number): Pointer;
	CGImageCreate(width: number, height: number, bitsPerComponent: number, bitsPerPixel: number, stride: number, space: number, bitmapInfo: number, provider: number, decode: Pointer, interpolate: number, intent: number): Pointer;
	CGImageRelease(image: number): void;
	CGDataProviderCreateWithData(info: Pointer, bytes: Uint8Array, length: number, releaseData: Pointer): Pointer;
	CGDataProviderCopyData(provider: number): Pointer;
	CGDataProviderRelease(provider: number): void;
	CGBitmapContextCreate(pixels: Uint8Array, width: number, height: number, bits: number, stride: number, space: number, alpha: number): Pointer;
	CGContextDrawImage(context: number, x: number, y: number, width: number, height: number, image: number): void;
	CGContextRelease(context: number): void;
};
type ImageIO = {
	CGImageSourceCreateWithData(data: number, options: Pointer): Pointer;
	CGImageSourceCreateImageAtIndex(source: number, index: number, options: Pointer): Pointer;
	CGImageDestinationCreateWithData(sink: number, type: number, count: number, options: Pointer): Pointer;
	CGImageDestinationAddImage(dest: number, image: number, props: Pointer): void;
	CGImageDestinationFinalize(dest: number): number;
};
type VImage = {
	vImageBuffer_InitWithCGImage(buffer: Uint8Array, format: Uint8Array, backgroundColor: Pointer, image: number, flags: number): number;
	vImageUnpremultiplyData_RGBA8888(src: Uint8Array, dst: Uint8Array, flags: number): number;
	vImageScale_ARGB8888(src: Uint8Array, dst: Uint8Array, temporary: Pointer, flags: number): number;
};

let systemLib: NativeLibrary<LibSystem> | null | undefined;
let objcLib: NativeLibrary<ObjC> | null | undefined;
let foundationLib: NativeLibrary<CF> | null | undefined;
let graphicsLib: NativeLibrary<Graphics> | null | undefined;
let ioLib: NativeLibrary<ImageIO> | null | undefined;
let vectorLib: NativeLibrary<VImage> | null | undefined;

function libSystem(): LibSystem | undefined {
	if (systemLib === undefined) systemLib = loadImageLibrary<LibSystem>(["/usr/lib/libSystem.B.dylib"], {
		dlopen: symbol("ptr", "cstring", "i32"), dlclose: symbol("i32", "ptr"), dlsym: symbol("ptr", "ptr", "cstring"),
	});
	return systemLib?.symbols;
}

function objcRuntime(): ObjC | undefined {
	if (objcLib === undefined) objcLib = loadImageLibrary<ObjC>(["/usr/lib/libobjc.A.dylib"], {
		objc_autoreleasePoolPush: symbol("ptr"),
		objc_autoreleasePoolPop: symbol("void", "ptr"),
		objc_getClass: symbol("ptr", "cstring"),
		sel_registerName: symbol("ptr", "cstring"),
		// The message sends below use zero or one pointer argument and return an object or NSInteger.
		objc_msgSend: symbol("i64_fast", "ptr", "ptr", "ptr"),
	});
	return objcLib?.symbols;
}

function foundation(): CF | undefined {
	if (foundationLib === undefined) foundationLib = loadImageLibrary<CF>([CORE], {
		CFRelease: symbol("void", "ptr"),
		CFDataCreateWithBytesNoCopy: symbol("ptr", "ptr", "ptr", "i64_fast", "ptr"),
		CFDataCreateMutable: symbol("ptr", "ptr", "i64_fast"),
		CFDataGetLength: symbol("i64_fast", "ptr"),
		CFDataGetBytePtr: symbol("ptr", "ptr"),
		CFStringCreateWithCString: symbol("ptr", "ptr", "cstring", "u32"),
		CFNumberCreate: symbol("ptr", "ptr", "i32", "ptr"),
		CFDictionaryCreate: symbol("ptr", "ptr", "ptr", "ptr", "i64_fast", "ptr", "ptr"),
	});
	return foundationLib?.symbols;
}

function graphics(): Graphics | undefined {
	if (graphicsLib === undefined) graphicsLib = loadImageLibrary<Graphics>([GRAPHICS], {
		CGColorSpaceCreateDeviceRGB: symbol("ptr"),
		CGColorSpaceRelease: symbol("void", "ptr"),
		CGImageGetWidth: symbol("u64_fast", "ptr"),
		CGImageGetHeight: symbol("u64_fast", "ptr"),
		CGImageGetAlphaInfo: symbol("u32", "ptr"),
		CGImageGetDataProvider: symbol("ptr", "ptr"),
		CGImageCreate: symbol("ptr", "u64_fast", "u64_fast", "u64_fast", "u64_fast", "u64_fast", "ptr", "u32", "ptr", "ptr", "u8", "i32"),
		CGImageRelease: symbol("void", "ptr"),
		CGDataProviderCreateWithData: symbol("ptr", "ptr", "ptr", "u64_fast", "ptr"),
		CGDataProviderCopyData: symbol("ptr", "ptr"),
		CGDataProviderRelease: symbol("void", "ptr"),
		CGBitmapContextCreate: symbol("ptr", "ptr", "u64_fast", "u64_fast", "u64_fast", "u64_fast", "ptr", "u32"),
		// CGRect is a homogeneous floating-point aggregate only on the arm64 ABI.
		CGContextDrawImage: symbol("void", "ptr", "f64", "f64", "f64", "f64", "ptr"),
		CGContextRelease: symbol("void", "ptr"),
	});
	return graphicsLib?.symbols;
}

function imageIO(): ImageIO | undefined {
	if (ioLib === undefined) ioLib = loadImageLibrary<ImageIO>([IMAGE], {
		CGImageSourceCreateWithData: symbol("ptr", "ptr", "ptr"),
		CGImageSourceCreateImageAtIndex: symbol("ptr", "ptr", "u64_fast", "ptr"),
		CGImageDestinationCreateWithData: symbol("ptr", "ptr", "ptr", "u64_fast", "ptr"),
		CGImageDestinationAddImage: symbol("void", "ptr", "ptr", "ptr"),
		CGImageDestinationFinalize: symbol("u8", "ptr"),
	});
	return ioLib?.symbols;
}

function vImage(): VImage | undefined {
	if (vectorLib === undefined) vectorLib = loadImageLibrary<VImage>([ACCELERATE], {
		vImageBuffer_InitWithCGImage: symbol("i64_fast", "ptr", "ptr", "ptr", "ptr", "u32"),
		vImageUnpremultiplyData_RGBA8888: symbol("i64_fast", "ptr", "ptr", "u32"),
		vImageScale_ARGB8888: symbol("i64_fast", "ptr", "ptr", "ptr", "u32"),
	});
	return vectorLib?.symbols;
}

function globalAddresses(path: string, names: string[]): Pointer[] {
	const system = libSystem();
	const handle = system?.dlopen(path, 1);
	if (!system || !handle) return names.map(() => null);
	try { return names.map((name) => system.dlsym(handle, name)); }
	finally { system.dlclose(handle); } // the FFI module keeps its original dlopen handle live
}

function imageBuffer(rgba: Uint8Array, width: number, height: number): Uint8Array {
	const buffer = new Uint8Array(32), view = dataView(buffer);
	view.setBigUint64(0, BigInt(addressOf(rgba)), true);
	view.setBigUint64(8, BigInt(height), true);
	view.setBigUint64(16, BigInt(width), true);
	view.setBigUint64(24, BigInt(width * 4), true);
	return buffer;
}

let nullAllocator: Pointer | undefined;
function withImage<T>(bytes: Uint8Array, callback: (cg: Graphics, image: number) => T): T | null {
	if (process.platform !== "darwin") return null;
	const obj = objcRuntime(), cf = foundation(), io = imageIO(), cg = graphics();
	if (!obj || !cf || !io || !cg) return null;
	if (nullAllocator === undefined) {
		const [address] = globalAddresses(CORE, ["kCFAllocatorNull"]);
		nullAllocator = address ? readPointer(address) : null;
	}
	if (!nullAllocator) return null;
	const pool = obj.objc_autoreleasePoolPush();
	let data: Pointer = null, source: Pointer = null, image: Pointer = null;
	try {
		data = cf.CFDataCreateWithBytesNoCopy(null, bytes, bytes.length, nullAllocator);
		if (data) source = io.CGImageSourceCreateWithData(data, null);
		if (source) image = io.CGImageSourceCreateImageAtIndex(source, 0, null);
		if (!image) throw imageError("ERR_IMAGE_DECODE_FAILED");
		return callback(cg, image);
	} finally {
		if (image) cg.CGImageRelease(image);
		if (source) cf.CFRelease(source);
		if (data) cf.CFRelease(data);
		obj.objc_autoreleasePoolPop(pool);
		// CFData borrowed this span until its release above.
		void bytes.byteLength;
	}
}

export function darwinSize(bytes: Uint8Array): [number, number] | null {
	return withImage(bytes, (cg, image) => [cg.CGImageGetWidth(image), cg.CGImageGetHeight(image)]);
}

export function decodeDarwin(bytes: Uint8Array, maxPixels: number): Raster | null {
	return withImage(bytes, (cg, image) => {
		const vector = vImage(), cf = foundation();
		if (!vector || !cf) return null;
		const width = cg.CGImageGetWidth(image), height = cg.CGImageGetHeight(image);
		guardPixels(width, height, maxPixels);
		const rgba = allocateBytes(width * height * 4);
		const buffer = imageBuffer(rgba, width, height);
		const color = cg.CGColorSpaceCreateDeviceRGB();
		if (!color) return null;
		try {
			const format = new Uint8Array(40), fields = dataView(format);
			fields.setUint32(0, 8, true); fields.setUint32(4, 32, true);
			fields.setBigUint64(8, BigInt(color), true); fields.setUint32(16, ALPHA_LAST, true);
			const status = vector.vImageBuffer_InitWithCGImage(buffer, format, null, image, NO_ALLOCATE);
			if (status === 0) {
				if (Number(dataView(buffer).getBigUint64(0, true)) !== addressOf(rgba)) throw imageError("ERR_IMAGE_DECODE_FAILED");
			} else {
				// Packed 10-bit HEVC is drawn by CoreGraphics if vImage cannot convert it.
				if (process.arch !== "arm64") throw imageError("ERR_IMAGE_DECODE_FAILED");
				rgba.fill(0);
				const ctx = cg.CGBitmapContextCreate(rgba, width, height, 8, width * 4, color, PREMULTIPLIED_ALPHA_LAST);
				if (!ctx) throw imageError("ERR_IMAGE_DECODE_FAILED");
				try { cg.CGContextDrawImage(ctx, 0, 0, width, height, image); }
				finally { cg.CGContextRelease(ctx); }
				const fresh = imageBuffer(rgba, width, height);
				if (vector.vImageUnpremultiplyData_RGBA8888(fresh, fresh, DO_NOT_TILE) !== 0) throw imageError("ERR_IMAGE_DECODE_FAILED");
			}
			const alpha = cg.CGImageGetAlphaInfo(image);
			if (alpha === 0 || alpha === 5 || alpha === 6) {
				for (let i = 3; i < rgba.length; i += 4) if (rgba[i] !== 255) throw imageError("ERR_IMAGE_DECODE_FAILED");
			} else {
				let any = false;
				for (let i = 3; i < rgba.length; i += 4) if (rgba[i] !== 0) { any = true; break; }
				if (!any) {
					const provider = cg.CGImageGetDataProvider(image);
					const result = provider && cg.CGDataProviderCopyData(provider);
					if (!result) throw imageError("ERR_IMAGE_DECODE_FAILED");
					cf.CFRelease(result);
				}
			}
			return { width, height, rgba };
		} finally { cg.CGColorSpaceRelease(color); }
	});
}

const utis: Record<OutputFormat, string> = { jpeg: "public.jpeg", png: "public.png", webp: "org.webmproject.webp", heic: "public.heic", avif: "public.avif" };
let cfKeys: { quality: Pointer; keys: Pointer; values: Pointer; jfif: Pointer; progressive: Pointer; trueValue: Pointer } | undefined;

function cfDataBytes(cf: CF, data: number): Uint8Array | undefined {
	const length = cf.CFDataGetLength(data), pointer = cf.CFDataGetBytePtr(data);
	if (!pointer || length <= 0) return undefined;
	return foreignBytes(pointer, length).slice();
}

export function encodeDarwin({ rgba, width, height }: Raster, options: Encoding): Uint8Array | null {
	if (process.platform !== "darwin") return null;
	const obj = objcRuntime(), cf = foundation(), io = imageIO(), cg = graphics();
	if (!obj || !cf || !io || !cg) return null;
	if (!cfKeys) {
		const [quality, jfif, progressive] = globalAddresses(IMAGE, ["kCGImageDestinationLossyCompressionQuality", "kCGImagePropertyJFIFDictionary", "kCGImagePropertyJFIFIsProgressive"]);
		const [keys, values, trueValue] = globalAddresses(CORE, ["kCFTypeDictionaryKeyCallBacks", "kCFTypeDictionaryValueCallBacks", "kCFBooleanTrue"]);
		cfKeys = { quality: quality && readPointer(quality), jfif: jfif && readPointer(jfif), progressive: progressive && readPointer(progressive), keys, values, trueValue: trueValue && readPointer(trueValue) };
	}
	const { quality, keys, values, jfif, progressive, trueValue } = cfKeys;
	if (!quality || !keys || !values) return null;
	const pool = obj.objc_autoreleasePoolPush();
	let color: Pointer = null, provider: Pointer = null, image: Pointer = null;
	let uti: Pointer = null, data: Pointer = null, dest: Pointer = null;
	let number: Pointer = null, props: Pointer = null, jfifProps: Pointer = null;
	try {
		color = cg.CGColorSpaceCreateDeviceRGB();
		provider = cg.CGDataProviderCreateWithData(null, rgba, rgba.length, null);
		if (!color || !provider) return null;
		image = cg.CGImageCreate(width, height, 8, 32, width * 4, color, ALPHA_LAST, provider, null, 0, 0);
		if (!image) throw imageError("ERR_IMAGE_ENCODE_FAILED");
		uti = cf.CFStringCreateWithCString(null, utis[options.format], UTF8);
		data = cf.CFDataCreateMutable(null, 0);
		if (!uti || !data) return null;
		dest = io.CGImageDestinationCreateWithData(data, uti, 1, null);
		if (!dest) return null;
		number = cf.CFNumberCreate(null, 13, new Float64Array([options.quality / 100]));
		if (!number) throw imageError("ERR_OUT_OF_MEMORY");
		if (options.format === "jpeg" && options.progressive && jfif && progressive && trueValue) {
			jfifProps = cf.CFDictionaryCreate(null, new BigUint64Array([BigInt(progressive)]), new BigUint64Array([BigInt(trueValue)]), 1, keys, values);
		}
		props = jfifProps && jfif ? cf.CFDictionaryCreate(null, new BigUint64Array([BigInt(quality), BigInt(jfif)]), new BigUint64Array([BigInt(number), BigInt(jfifProps)]), 2, keys, values)
			: cf.CFDictionaryCreate(null, new BigUint64Array([BigInt(quality)]), new BigUint64Array([BigInt(number)]), 1, keys, values);
		if (!props) throw imageError("ERR_OUT_OF_MEMORY");
		io.CGImageDestinationAddImage(dest, image, props);
		if (io.CGImageDestinationFinalize(dest) === 0) throw imageError("ERR_IMAGE_ENCODE_FAILED");
		const output = cfDataBytes(cf, data);
		if (!output) throw imageError("ERR_IMAGE_ENCODE_FAILED");
		if (options.format === "jpeg" && options.progressive) {
			for (const segment of jpegSegments(output)) if (segment.marker === 0xc2) return output;
			return null; // This ImageIO encoder ignored the progressive option.
		}
		return output;
	} finally {
		if (props) cf.CFRelease(props);
		if (jfifProps) cf.CFRelease(jfifProps);
		if (number) cf.CFRelease(number);
		if (dest) cf.CFRelease(dest);
		if (data) cf.CFRelease(data);
		if (uti) cf.CFRelease(uti);
		if (image) cg.CGImageRelease(image);
		if (provider) cg.CGDataProviderRelease(provider);
		if (color) cg.CGColorSpaceRelease(color);
		obj.objc_autoreleasePoolPop(pool);
		// The data provider borrowed this span until its release above.
		void rgba.byteLength;
	}
}

export function scaleDarwin(image: Raster, width: number, height: number): Raster | null {
	if (process.platform !== "darwin") return null;
	const vector = vImage();
	if (!vector) return null;
	const out = allocateBytes(width * height * 4);
	const status = vector.vImageScale_ARGB8888(imageBuffer(image.rgba, image.width, image.height), imageBuffer(out, width, height), null, EDGE_EXTEND | DO_NOT_TILE);
	return status === 0 ? { ...image, width, height, rgba: out } : null;
}

const pasteboardFormats = ["public.png", "public.heic", "public.heif", "public.avif", "public.jpeg", "org.webmproject.webp", "com.compuserve.gif", "com.microsoft.bmp", "public.tiff"];
let appKit: Pointer | undefined;
function withPasteboard<T>(callback: (objc: ObjC, pb: number) => T): T | null {
	if (process.platform !== "darwin") return null;
	const objc = objcRuntime();
	if (!objc) return null;
	let cls = objc.objc_getClass("NSPasteboard");
	if (!cls) {
		if (appKit === undefined) appKit = libSystem()?.dlopen(APPKIT, 1 | 8) ?? null; // RTLD_LAZY | RTLD_GLOBAL
		if (appKit) cls = objc.objc_getClass("NSPasteboard");
	}
	if (!cls) return null;
	const pool = objc.objc_autoreleasePoolPush();
	try {
		const pb = objc.objc_msgSend(cls, objc.sel_registerName("generalPasteboard"), null);
		return pb ? callback(objc, pb) : null;
	} finally { objc.objc_autoreleasePoolPop(pool); }
}

export function clipboardChangeCount(): number {
	return withPasteboard((objc, pb) => objc.objc_msgSend(pb, objc.sel_registerName("changeCount"), null)) ?? -1;
}

function clipboard<T>(callback: (cf: CF, data: number) => T): T | null {
	return withPasteboard((objc, pb) => {
		const cf = foundation();
		if (!cf) return null;
		const dataForType = objc.sel_registerName("dataForType:");
		for (const format of pasteboardFormats) {
			const type = cf.CFStringCreateWithCString(null, format, UTF8);
			if (!type) continue;
			let data: number;
			try { data = objc.objc_msgSend(pb, dataForType, type); }
			finally { cf.CFRelease(type); }
			if (data && cf.CFDataGetLength(data) > 0) return callback(cf, data);
		}
		return null;
	});
}

export function hasClipboardImage(): boolean { return clipboard(() => true) ?? false; }
export function clipboardImage(): Uint8Array | null { return clipboard(cfDataBytes) ?? null; }
