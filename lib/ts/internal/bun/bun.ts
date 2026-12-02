// internal:bun/bun — the `bun` module and the `Bun` global (src/runtime/api/BunObject.rs,
// UnsafeObject.rs and the `BunObject` binding definitions at bun-v1.4.4).
//
// `import … from "bun"` loads this module; its default export is the `Bun` object. Named
// imports expose the same values. Property attributes and order follow Bun's object.

import * as runtime from "internal:runtime";
import * as workers from "internal:worker";
import { parseJSONC, resolveSync } from "internal:modules";
import * as pyos from "py:os";
import * as sys from "py:sys";
import * as thread from "py:_thread";
import { Buffer } from "node:buffer";
import { indexOfLine } from "internal:buffer";
import { randomUUIDv5, randomUUIDv7 } from "internal:crypto/random";
import { codedError } from "internal:errors";
import { Archive } from "internal:bun/archive";
import { build } from "internal:bun/build";
import {
	deflateSync, gunzipSync, gzipSync, inflateSync,
	zstdCompress, zstdCompressSync, zstdDecompress, zstdDecompressSync,
} from "internal:bun/compression";
import { Cookie, CookieMap } from "internal:bun/cookie";
import { invalidArguments, outOfRange } from "internal:bun/errors";
import { bunInspect, bunInspectTable } from "internal:bun/inspect";
import { CryptoHasher } from "internal:bun/crypto-hasher";
import { stringWidth, stripANSI } from "internal:bun/display";
import { deepEquals, escapeHTML } from "internal:runtime";
import { embeddedFiles, file, stderr, stdin, stdout, write } from "internal:bun/files";
import { standalone } from "internal:bun/embedded";
import { Glob } from "internal:bun/glob";
import { hash } from "internal:bun/hash";
import { Image } from "internal:bun/image";
import { JSONL } from "internal:bun/jsonl";
import { SHA1, sha } from "internal:bun/legacy-hash";
import { markdown } from "internal:bun/markdown";
import { YAML } from "internal:bun/yaml";
import { plugin } from "internal:bun/plugin";
import { secrets } from "internal:bun/secrets";
import { semver } from "internal:bun/semver";
import { serve } from "internal:bun/serve";
import { SHA256 } from "internal:bun/sha256";
import { $ } from "internal:bun/shell";
import { connect, listen } from "internal:bun/socket";
import { spawn, spawnSync, startupEnv } from "internal:bun/spawn";
import { SQL, sql } from "internal:bun/sql";
import { Terminal } from "internal:bun/terminal";
import { TOML } from "internal:bun/toml";
import { Transpiler } from "internal:bun/transpiler";
import { fileURLToPath, nanoseconds, pathToFileURL, wrapAnsi } from "internal:bun/utilities";
import { MAX_PATH_BYTES, which as findExecutable } from "internal:bun/which";
import { ObjectDefineProperties, ObjectDefineProperty, StringPrototypeSlice, SymbolFor } from "internal:primordials";

/** A JS or Python value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

export const version = "1.4.4";
export const revision = "38afee6c84fcf48c0edb2466aa4b27d287a59c30";
export const version_with_sha = `v${version} (${StringPrototypeSlice(revision, 0, 9)})`;
/** Parses configuration documents with Bun's JSON-with-comments grammar. */
export const JSONC = { parse(input: unknown) { return parseJSONC(input); } };
export const argv: string[] = process.argv;
export const env = process.env;
export const isStandaloneExecutable = standalone !== undefined;
/** The working directory when `Bun` was first read (Bun's lazily cached `top_level_dir`, which `process.chdir` moves). */
export const cwd: string = process.cwd();
// `threading.main_thread().ident` is `_thread`'s main-thread ident; the built-in module spares
// loading `threading` (and with it Python's deferred `site`).
export const isMainThread: boolean = workers.context() === null && thread.get_ident() === thread._get_main_thread_ident();

/** `Bun.which(command, { PATH, cwd })`: the executable's path, or null. */
export function which(command?: unknown, options: unknown = undefined): string | null {
	const bin = command === undefined || command === null ? "" : String(command);
	const opts: Dynamic = options !== null && typeof options === "object" ? options : {};
	if (Buffer.byteLength(bin) >= MAX_PATH_BYTES) throw new Error("bin path is too long");
	const path = opts.PATH !== undefined ? String(opts.PATH) : startupEnv("PATH");
	const dir = opts.cwd !== undefined ? String(opts.cwd) : process.cwd();
	return findExecutable(path, dir, bin);
}

/** Convert a CSS color or RGB value to a color string, terminal escape, or channel tuple. */
export function color(input: unknown, format?: string): unknown {
	return runtime.color(input, format);
}

/** `Bun.gc(force)`: a full collection when `force`, else a young one; the heap size after it. */
export function gc(force?: unknown): number {
	return runtime.gc(Boolean(force));
}

/** `Bun.inspect(value, options)`: Bun's console formatter (what `console.log` prints), strings
 * quoted; `inspect.custom` is `util.inspect.custom`, `inspect.table` the `console.table` text. */
export function inspect(value?: unknown, options?: unknown): string {
	return bunInspect(value, options);
}
ObjectDefineProperties(inspect, {
	custom: { value: SymbolFor("nodejs.util.inspect.custom"), writable: true, enumerable: true, configurable: true },
	table: {
		value: function table(data?: unknown, properties?: unknown, options?: unknown): string {
			return bunInspectTable(data, properties, options);
		},
		writable: true,
		enumerable: true,
		configurable: true,
	},
});

/** Wait without blocking the event loop, for a duration or until an absolute date. */
export function sleep(duration: number | Date): Promise<void> {
	const ms = duration instanceof Date ? duration.getTime() - Date.now() : duration;
	if (typeof ms !== "number") throw new TypeError("sleep expects a number (milliseconds)");
	const { promise, resolve } = Promise.withResolvers<void>();
	setTimeout(resolve, ms);
	return promise;
}

/** `Bun.sleepSync(ms)`: blocks the thread. */
export function sleepSync(milliseconds?: unknown): void {
	if (typeof milliseconds !== "number") throw codedError("ERR_INVALID_ARG_TYPE", "milliseconds must be a number", TypeError);
	const ms = Number.isNaN(milliseconds) ? 0 : Math.trunc(Math.max(-2147483648, Math.min(2147483647, milliseconds)));
	if (ms < 0) throw codedError("ERR_INVALID_ARG_TYPE", `argument to sleepSync must not be negative, got ${ms}`, TypeError);
	runtime.sleepSync(ms);
}

/** `Bun.unsafe`. */
export const unsafe = {
	/** Sets how much the event loop collects after each turn (0 none, 1 young, 2 full); the previous level. */
	gcAggressionLevel(level: unknown = undefined): number {
		if (level === undefined || level === null) return runtime.gcAggressionLevel(undefined);
		const n = Number(level);
		const int = Number.isNaN(n) ? 0 : Math.trunc(Math.max(-2147483648, Math.min(2147483647, n)));
		return runtime.gcAggressionLevel(int);
	},
	/** The bytes of a buffer as a string: UTF-16 code units for a non-empty (Int|Uint)16Array, else Latin-1. */
	arrayBufferToString(buffer: unknown): string {
		const isBuffer = buffer instanceof ArrayBuffer || (typeof SharedArrayBuffer === "function" && buffer instanceof SharedArrayBuffer);
		if (!isBuffer && !(ArrayBuffer.isView(buffer) && !(buffer instanceof DataView))) throw invalidArguments("Expected an ArrayBuffer");
		if ((buffer instanceof Uint16Array || buffer instanceof Int16Array) && buffer.length > 0) {
			const units = buffer instanceof Uint16Array ? buffer : new Uint16Array(buffer.buffer, buffer.byteOffset, buffer.length);
			let text = "";
			for (let i = 0; i < units.length; i += 8192) text += String.fromCharCode.apply(null, units.subarray(i, i + 8192) as unknown as number[]);
			return text;
		}
		const view = isBuffer ? new Uint8Array(buffer as ArrayBuffer) : new Uint8Array((buffer as ArrayBufferView).buffer, (buffer as ArrayBufferView).byteOffset, (buffer as ArrayBufferView).byteLength);
		return Buffer.from(view.buffer, view.byteOffset, view.byteLength).toString("latin1");
	},
	/** Prints the heap's usage and collection counters to stderr. */
	mimallocDump(): void {
		const stream = sys.stderr;
		if (stream !== null) {
			stream.write(runtime.heapReport());
			stream.flush();
		}
	},
	/** The process's memory footprint in bytes, or undefined. */
	memoryFootprint(): number | undefined {
		return runtime.memoryFootprint();
	},
	/** Multiplies the JIT's hot thresholds by `scale` (>= 1) from now on. */
	setJITPolicy(scale: unknown): void {
		if (typeof scale !== "number") throw codedError("ERR_INVALID_ARG_TYPE", "scale must be a number", TypeError);
		if (!(Number.isFinite(scale) && scale >= 1)) throw outOfRange("scale", "a finite number >= 1", scale);
		runtime.setJitDeferral(scale);
	},
};

/** `Bun.main`: the entry script's resolved path until a program assigns another value. */
let overriddenMain: unknown;
let hasOverriddenMain = false;
let resolvedMain: string | undefined;

function getMain(): unknown {
	if (hasOverriddenMain) return overriddenMain;
	if (resolvedMain === undefined) {
		const script = process.argv[1];
		resolvedMain = typeof script === "string" && script.length > 0 ? String(pyos.path.realpath(script)) : "";
	}
	return resolvedMain;
}

export {
	$, Archive, build, connect, Cookie, CookieMap, CryptoHasher, deepEquals, deflateSync,
	embeddedFiles, escapeHTML, file, fileURLToPath, Glob, gunzipSync, gzipSync, hash, Image, indexOfLine, inflateSync,
	JSONL, listen, markdown, nanoseconds, pathToFileURL, plugin, randomUUIDv5, randomUUIDv7,
	resolveSync, secrets, semver, serve, sha, SHA1, SHA256, spawn, spawnSync, SQL, sql, sql as postgres,
	stderr, stdin, stdout, stringWidth, stripANSI, Terminal, TOML, Transpiler, wrapAnsi, write,
	YAML, zstdCompress, zstdCompressSync, zstdDecompress, zstdDecompressSync,
};
export const main: unknown = getMain();

const Bun: Dynamic = {};
const value = (writable: boolean, enumerable: boolean, v: unknown) => ({ value: v, writable, enumerable, configurable: false });
const members: [PropertyKey, PropertyDescriptor][] = [
	["$", value(true, true, $)],
	["Archive", value(true, true, Archive)],
	["Cookie", value(false, true, Cookie)],
	["CookieMap", value(false, true, CookieMap)],
	["CryptoHasher", value(true, true, CryptoHasher)],
	["Glob", value(true, true, Glob)],
	["Image", value(true, true, Image)],
	["SHA1", value(true, true, SHA1)],
	["SHA256", value(true, true, SHA256)],
	["JSONC", value(true, true, JSONC)],
	["JSONL", value(true, true, JSONL)],
	["markdown", value(true, true, markdown)],
	["TOML", value(true, true, TOML)],
	["YAML", value(true, true, YAML)],
	["Transpiler", value(true, true, Transpiler)],
	["embeddedFiles", value(true, true, embeddedFiles)],
	["argv", value(true, true, argv)],
	["build", value(true, true, build)],
	["connect", value(true, true, connect)],
	["cwd", value(true, false, cwd)],
	["color", value(true, true, color)],
	["deepEquals", value(true, true, deepEquals)],
	["deflateSync", value(true, true, deflateSync)],
	["env", value(false, true, env)],
	["escapeHTML", value(true, true, escapeHTML)],
	["file", value(true, true, file)],
	["fileURLToPath", value(true, true, fileURLToPath)],
	["gc", value(true, true, gc)],
	["gunzipSync", value(true, true, gunzipSync)],
	["gzipSync", value(true, true, gzipSync)],
	["hash", value(true, true, hash)],
	["indexOfLine", value(true, true, indexOfLine)],
	["inflateSync", value(true, true, inflateSync)],
	["inspect", value(true, true, inspect)],
	["isMainThread", value(false, true, isMainThread)],
	["isStandaloneExecutable", value(false, true, isStandaloneExecutable)],
	["listen", value(true, true, listen)],
	[
		"main",
		{
			get: getMain,
			set(next: unknown) {
				overriddenMain = next;
				hasOverriddenMain = true;
			},
			enumerable: true,
			configurable: false,
		},
	],
	["nanoseconds", value(true, true, nanoseconds)],
	["version_with_sha", value(false, false, version_with_sha)],
	["pathToFileURL", value(true, true, pathToFileURL)],
	["plugin", value(true, true, plugin)],
	["randomUUIDv7", value(true, true, randomUUIDv7)],
	["randomUUIDv5", value(true, true, randomUUIDv5)],
	["resolveSync", value(true, true, resolveSync)],
	["revision", value(false, true, revision)],
	["semver", value(false, true, semver)],
	["sql", value(true, true, sql)],
	["postgres", value(true, true, sql)],
	["SQL", value(true, true, SQL)],
	["serve", value(true, true, serve)],
	["sha", value(true, true, sha)],
	["sleep", value(true, true, sleep)],
	["sleepSync", value(true, true, sleepSync)],
	["spawn", value(true, true, spawn)],
	["spawnSync", value(true, true, spawnSync)],
	["stderr", value(true, true, stderr)],
	["stdin", value(true, true, stdin)],
	["stdout", value(true, true, stdout)],
	["stringWidth", value(true, true, stringWidth)],
	["stripANSI", value(true, true, stripANSI)],
	["wrapAnsi", value(true, true, wrapAnsi)],
	["Terminal", value(true, true, Terminal)],
	["unsafe", value(true, true, unsafe)],
	["version", value(false, true, version)],
	["which", value(true, true, which)],
	["secrets", value(true, true, secrets)],
	["write", value(true, true, write)],
	["zstdCompressSync", value(true, true, zstdCompressSync)],
	["zstdDecompressSync", value(true, true, zstdDecompressSync)],
	["zstdCompress", value(true, true, zstdCompress)],
	["zstdDecompress", value(true, true, zstdDecompress)],
	[Symbol.toStringTag, { value: "Bun", writable: false, enumerable: false, configurable: true }],
];
for (let i = 0; i < members.length; i++) ObjectDefineProperty(Bun, members[i][0], members[i][1]);

export default Bun;
