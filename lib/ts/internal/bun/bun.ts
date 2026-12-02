// internal:bun/bun — the `bun` module and the `Bun` global (src/runtime/api/BunObject.rs,
// UnsafeObject.rs and the `BunObject` binding definitions at bun-v1.4.4).
//
// `import … from "bun"` loads this module; its default export is the `Bun` object. Named
// imports expose the same values. Property attributes and order follow Bun's object.

import * as runtime from "internal:runtime";
import * as workers from "internal:worker";
import { builtin, lazyExport, lazyProperty, parseJSONC, resolveSync } from "internal:modules";
import * as sys from "py:sys";
import { importModule } from "internal:py";
import * as thread from "py:_thread";
import { Buffer } from "node:buffer";
import { indexOfLine } from "internal:buffer";
import { codedError } from "internal:errors";
import { invalidArguments, outOfRange } from "internal:bun/errors";
import type * as Inspect from "internal:bun/inspect";
import { deepEquals, escapeHTML } from "internal:runtime";
import { standalone } from "internal:bun/embedded";
import type * as Sockets from "internal:bun/socket";
import { MAX_PATH_BYTES, which as findExecutable } from "internal:bun/which";
import type * as ArchiveModule from "internal:bun/archive";
import type * as BuildModule from "internal:bun/build";
import type * as CompressionModule from "internal:bun/compression";
import type * as CookieModule from "internal:bun/cookie";
import type * as CryptoHasherModule from "internal:bun/crypto-hasher";
import type * as CryptoRandomModule from "internal:crypto/random";
import type * as DisplayModule from "internal:bun/display";
import type * as FilesModule from "internal:bun/files";
import type * as GlobModule from "internal:bun/glob";
import type * as HashModule from "internal:bun/hash";
import type * as ImageModule from "internal:bun/image";
import type * as JsonlModule from "internal:bun/jsonl";
import type * as LegacyHashModule from "internal:bun/legacy-hash";
import type * as MarkdownModule from "internal:bun/markdown";
import type * as PluginModule from "internal:bun/plugin";
import type * as SecretsModule from "internal:bun/secrets";
import type * as SemverModule from "internal:bun/semver";
import type * as ServeModule from "internal:bun/serve";
import type * as Sha256Module from "internal:bun/sha256";
import type * as ShellModule from "internal:bun/shell";
import type * as SpawnModule from "internal:bun/spawn";
import type * as SqlModule from "internal:bun/sql";
import type * as TerminalModule from "internal:bun/terminal";
import type * as TomlModule from "internal:bun/toml";
import type * as TranspilerModule from "internal:bun/transpiler";
import type * as UtilitiesModule from "internal:bun/utilities";
import type * as YamlModule from "internal:bun/yaml";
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
	const path = opts.PATH !== undefined ? String(opts.PATH) : (builtin("internal:bun/spawn", true) as typeof SpawnModule).startupEnv("PATH");
	const dir = opts.cwd !== undefined ? String(opts.cwd) : process.cwd();
	return findExecutable(path, dir, bin);
}

// TCP and TLS sockets load with the first `Bun.connect` or `Bun.listen`.
let socketModule: typeof Sockets | undefined;

/** `Bun.listen(options)`: a TCP or Unix socket server. */
export function listen(options: unknown): ReturnType<typeof Sockets.listen> {
	return (socketModule ??= builtin("internal:bun/socket")).listen(options);
}

/** `Bun.connect(options)`: a TCP or Unix socket client, a promise of the connected socket. */
export function connect(options: unknown): ReturnType<typeof Sockets.connect> {
	return (socketModule ??= builtin("internal:bun/socket")).connect(options);
}

/** Convert a CSS color or RGB value to a color string, terminal escape, or channel tuple. */
export function color(input: unknown, format?: string): unknown {
	return runtime.color(input, format);
}

/** `Bun.gc(force)`: a full collection when `force`, else a young one; the heap size after it. */
export function gc(force?: unknown): number {
	return runtime.gc(Boolean(force));
}

// The console formatter (and its error printer) loads with the first `Bun.inspect` or
// `console.log`, not with `Bun`.
let inspectModule: typeof Inspect | undefined;
const inspector = (): typeof Inspect => inspectModule ??= builtin("internal:bun/inspect");

/** `Bun.inspect(value, options)`: Bun's console formatter (what `console.log` prints), strings
 * quoted; `inspect.custom` is `util.inspect.custom`, `inspect.table` the `console.table` text. */
export function inspect(value?: unknown, options?: unknown): string {
	return inspector().bunInspect(value, options);
}
ObjectDefineProperties(inspect, {
	custom: { value: SymbolFor("nodejs.util.inspect.custom"), writable: true, enumerable: true, configurable: true },
	table: {
		value: function table(data?: unknown, properties?: unknown, options?: unknown): string {
			return inspector().bunInspectTable(data, properties, options);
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
	return hasOverriddenMain ? overriddenMain : resolveMain();
}

/** The entry script's resolved path (a `realpath`, so made on first use). */
function resolveMain(): string {
	if (resolvedMain === undefined) {
		const script = process.argv[1];
		resolvedMain = typeof script === "string" && script.length > 0 ? String(importModule("os").path.realpath(script)) : "";
	}
	return resolvedMain;
}

export { deepEquals, escapeHTML, indexOfLine, resolveSync };
// The members (and named exports) whose module loads with their first use, not with `Bun`:
// name → [module, its export]. Each reads the module's export, so `Bun.Glob` is the `Glob`
// that `import { Glob } from "bun"` and `internal:bun/glob` give.
export let $: typeof ShellModule.$;
export let Archive: typeof ArchiveModule.Archive;
export let build: typeof BuildModule.build;
export let Cookie: typeof CookieModule.Cookie;
export let CookieMap: typeof CookieModule.CookieMap;
export let CryptoHasher: typeof CryptoHasherModule.CryptoHasher;
export let deflateSync: typeof CompressionModule.deflateSync;
export let embeddedFiles: typeof FilesModule.embeddedFiles;
export let file: typeof FilesModule.file;
export let fileURLToPath: typeof UtilitiesModule.fileURLToPath;
export let Glob: typeof GlobModule.Glob;
export let gunzipSync: typeof CompressionModule.gunzipSync;
export let gzipSync: typeof CompressionModule.gzipSync;
export let hash: typeof HashModule.hash;
export let Image: typeof ImageModule.Image;
export let inflateSync: typeof CompressionModule.inflateSync;
export let JSONL: typeof JsonlModule.JSONL;
export let markdown: typeof MarkdownModule.markdown;
export let nanoseconds: typeof UtilitiesModule.nanoseconds;
export let pathToFileURL: typeof UtilitiesModule.pathToFileURL;
export let plugin: typeof PluginModule.plugin;
export let randomUUIDv5: typeof CryptoRandomModule.randomUUIDv5;
export let randomUUIDv7: typeof CryptoRandomModule.randomUUIDv7;
export let secrets: typeof SecretsModule.secrets;
export let semver: typeof SemverModule.semver;
export let serve: typeof ServeModule.serve;
export let sha: typeof LegacyHashModule.sha;
export let SHA1: typeof LegacyHashModule.SHA1;
export let SHA256: typeof Sha256Module.SHA256;
export let spawn: typeof SpawnModule.spawn;
export let spawnSync: typeof SpawnModule.spawnSync;
export let SQL: typeof SqlModule.SQL;
export let sql: typeof SqlModule.sql;
export let postgres: typeof SqlModule.sql;
export let stderr: typeof FilesModule.stderr;
export let stdin: typeof FilesModule.stdin;
export let stdout: typeof FilesModule.stdout;
export let stringWidth: typeof DisplayModule.stringWidth;
export let stripANSI: typeof DisplayModule.stripANSI;
export let Terminal: typeof TerminalModule.Terminal;
export let TOML: typeof TomlModule.TOML;
export let Transpiler: typeof TranspilerModule.Transpiler;
export let wrapAnsi: typeof UtilitiesModule.wrapAnsi;
export let write: typeof FilesModule.write;
export let YAML: typeof YamlModule.YAML;
export let zstdCompress: typeof CompressionModule.zstdCompress;
export let zstdCompressSync: typeof CompressionModule.zstdCompressSync;
export let zstdDecompress: typeof CompressionModule.zstdDecompress;
export let zstdDecompressSync: typeof CompressionModule.zstdDecompressSync;
const deferred: Record<string, readonly [string, string]> = {
	__proto__: null,
	$: ["internal:bun/shell", "$"],
	Archive: ["internal:bun/archive", "Archive"],
	build: ["internal:bun/build", "build"],
	Cookie: ["internal:bun/cookie", "Cookie"],
	CookieMap: ["internal:bun/cookie", "CookieMap"],
	CryptoHasher: ["internal:bun/crypto-hasher", "CryptoHasher"],
	deflateSync: ["internal:bun/compression", "deflateSync"],
	embeddedFiles: ["internal:bun/files", "embeddedFiles"],
	file: ["internal:bun/files", "file"],
	fileURLToPath: ["internal:bun/utilities", "fileURLToPath"],
	Glob: ["internal:bun/glob", "Glob"],
	gunzipSync: ["internal:bun/compression", "gunzipSync"],
	gzipSync: ["internal:bun/compression", "gzipSync"],
	hash: ["internal:bun/hash", "hash"],
	Image: ["internal:bun/image", "Image"],
	inflateSync: ["internal:bun/compression", "inflateSync"],
	JSONL: ["internal:bun/jsonl", "JSONL"],
	markdown: ["internal:bun/markdown", "markdown"],
	nanoseconds: ["internal:bun/utilities", "nanoseconds"],
	pathToFileURL: ["internal:bun/utilities", "pathToFileURL"],
	plugin: ["internal:bun/plugin", "plugin"],
	randomUUIDv5: ["internal:crypto/random", "randomUUIDv5"],
	randomUUIDv7: ["internal:crypto/random", "randomUUIDv7"],
	secrets: ["internal:bun/secrets", "secrets"],
	semver: ["internal:bun/semver", "semver"],
	serve: ["internal:bun/serve", "serve"],
	sha: ["internal:bun/legacy-hash", "sha"],
	SHA1: ["internal:bun/legacy-hash", "SHA1"],
	SHA256: ["internal:bun/sha256", "SHA256"],
	spawn: ["internal:bun/spawn", "spawn"],
	spawnSync: ["internal:bun/spawn", "spawnSync"],
	SQL: ["internal:bun/sql", "SQL"],
	sql: ["internal:bun/sql", "sql"],
	postgres: ["internal:bun/sql", "sql"],
	stderr: ["internal:bun/files", "stderr"],
	stdin: ["internal:bun/files", "stdin"],
	stdout: ["internal:bun/files", "stdout"],
	stringWidth: ["internal:bun/display", "stringWidth"],
	stripANSI: ["internal:bun/display", "stripANSI"],
	Terminal: ["internal:bun/terminal", "Terminal"],
	TOML: ["internal:bun/toml", "TOML"],
	Transpiler: ["internal:bun/transpiler", "Transpiler"],
	wrapAnsi: ["internal:bun/utilities", "wrapAnsi"],
	write: ["internal:bun/files", "write"],
	YAML: ["internal:bun/yaml", "YAML"],
	zstdCompress: ["internal:bun/compression", "zstdCompress"],
	zstdCompressSync: ["internal:bun/compression", "zstdCompressSync"],
	zstdDecompress: ["internal:bun/compression", "zstdDecompress"],
	zstdDecompressSync: ["internal:bun/compression", "zstdDecompressSync"],
};
// Null prototypes, indexed reads: this can first load after program code changed the intrinsics.
const computes: Record<string, () => unknown> = { __proto__: null } as Record<string, () => unknown>;
for (const name in deferred) {
	const specifier = deferred[name][0];
	const binding = deferred[name][1];
	const compute = (): unknown => builtin(specifier, true)[binding];
	computes[name] = compute;
	lazyExport(import.meta, name, compute);
}
export let main: string;
lazyExport(import.meta, "main", resolveMain);

const Bun: Dynamic = {};
const value = (writable: boolean, enumerable: boolean, v: unknown) => ({ value: v, writable, enumerable, configurable: false });
/** A non-configurable data member made on first use ([`lazyProperty`]): its descriptor stays Bun's. */
type Deferred = { compute: () => unknown; writable: boolean; enumerable: boolean };
const deferredMember = (writable: boolean, enumerable: boolean, name: string): Deferred => ({ compute: computes[name], writable, enumerable });
const members: [PropertyKey, PropertyDescriptor | Deferred][] = [
	["$", deferredMember(true, true, "$")],
	["Archive", deferredMember(true, true, "Archive")],
	["Cookie", deferredMember(false, true, "Cookie")],
	["CookieMap", deferredMember(false, true, "CookieMap")],
	["CryptoHasher", deferredMember(true, true, "CryptoHasher")],
	["Glob", deferredMember(true, true, "Glob")],
	["Image", deferredMember(true, true, "Image")],
	["SHA1", deferredMember(true, true, "SHA1")],
	["SHA256", deferredMember(true, true, "SHA256")],
	["JSONC", value(true, true, JSONC)],
	["JSONL", deferredMember(true, true, "JSONL")],
	["markdown", deferredMember(true, true, "markdown")],
	["TOML", deferredMember(true, true, "TOML")],
	["YAML", deferredMember(true, true, "YAML")],
	["Transpiler", deferredMember(true, true, "Transpiler")],
	["embeddedFiles", deferredMember(true, true, "embeddedFiles")],
	["argv", value(true, true, argv)],
	["build", deferredMember(true, true, "build")],
	["connect", value(true, true, connect)],
	["cwd", value(true, false, cwd)],
	["color", value(true, true, color)],
	["deepEquals", value(true, true, deepEquals)],
	["deflateSync", deferredMember(true, true, "deflateSync")],
	["env", value(false, true, env)],
	["escapeHTML", value(true, true, escapeHTML)],
	["file", deferredMember(true, true, "file")],
	["fileURLToPath", deferredMember(true, true, "fileURLToPath")],
	["gc", value(true, true, gc)],
	["gunzipSync", deferredMember(true, true, "gunzipSync")],
	["gzipSync", deferredMember(true, true, "gzipSync")],
	["hash", deferredMember(true, true, "hash")],
	["indexOfLine", value(true, true, indexOfLine)],
	["inflateSync", deferredMember(true, true, "inflateSync")],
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
	["nanoseconds", deferredMember(true, true, "nanoseconds")],
	["version_with_sha", value(false, false, version_with_sha)],
	["pathToFileURL", deferredMember(true, true, "pathToFileURL")],
	["plugin", deferredMember(true, true, "plugin")],
	["randomUUIDv7", deferredMember(true, true, "randomUUIDv7")],
	["randomUUIDv5", deferredMember(true, true, "randomUUIDv5")],
	["resolveSync", value(true, true, resolveSync)],
	["revision", value(false, true, revision)],
	["semver", deferredMember(false, true, "semver")],
	["sql", deferredMember(true, true, "sql")],
	["postgres", deferredMember(true, true, "postgres")],
	["SQL", deferredMember(true, true, "SQL")],
	["serve", deferredMember(true, true, "serve")],
	["sha", deferredMember(true, true, "sha")],
	["sleep", value(true, true, sleep)],
	["sleepSync", value(true, true, sleepSync)],
	["spawn", deferredMember(true, true, "spawn")],
	["spawnSync", deferredMember(true, true, "spawnSync")],
	["stderr", deferredMember(true, true, "stderr")],
	["stdin", deferredMember(true, true, "stdin")],
	["stdout", deferredMember(true, true, "stdout")],
	["stringWidth", deferredMember(true, true, "stringWidth")],
	["stripANSI", deferredMember(true, true, "stripANSI")],
	["wrapAnsi", deferredMember(true, true, "wrapAnsi")],
	["Terminal", deferredMember(true, true, "Terminal")],
	["unsafe", value(true, true, unsafe)],
	["version", value(false, true, version)],
	["which", value(true, true, which)],
	["secrets", deferredMember(true, true, "secrets")],
	["write", deferredMember(true, true, "write")],
	["zstdCompressSync", deferredMember(true, true, "zstdCompressSync")],
	["zstdDecompressSync", deferredMember(true, true, "zstdDecompressSync")],
	["zstdCompress", deferredMember(true, true, "zstdCompress")],
	["zstdDecompress", deferredMember(true, true, "zstdDecompress")],
	[Symbol.toStringTag, { value: "Bun", writable: false, enumerable: false, configurable: true }],
];
for (let i = 0; i < members.length; i++) {
	const key = members[i][0];
	const descriptor = members[i][1];
	if ("compute" in descriptor) lazyProperty(Bun, key, descriptor.compute, descriptor.writable, descriptor.enumerable, false);
	else ObjectDefineProperty(Bun, key, descriptor);
}

export default Bun;
