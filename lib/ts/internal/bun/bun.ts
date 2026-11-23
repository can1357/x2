// internal:bun/bun — the `bun` module and the `Bun` global (src/runtime/api/BunObject.rs,
// UnsafeObject.rs and the `BunObject` binding definitions at bun-v1.4.4).
//
// `import … from "bun"` loads this module; its default export is the `Bun` object. Members
// arrive with the roadmap's milestones (docs/roadmap/bun-compat.md P5): processes (`spawn`,
// `spawnSync`, `which`, `Terminal`, `argv`, `main`, `cwd`, `env`, `isMainThread`) and the
// runtime utilities the test harness needs (`gc`, `sleepSync`, `unsafe`, `version`,
// `revision`, `version_with_sha`). Property attributes and order follow Bun's object.

import * as runtime from "internal:runtime";
import * as workers from "internal:worker";
import * as pyos from "py:os";
import * as sys from "py:sys";
import * as threading from "py:threading";
import { Buffer } from "node:buffer";
import { codedError } from "internal:errors";
import { invalidArguments, outOfRange } from "internal:bun/errors";
import { bunInspect, bunInspectTable } from "internal:bun/inspect";
import { spawn, spawnSync, startupEnv } from "internal:bun/spawn";
import { Terminal } from "internal:bun/terminal";
import { MAX_PATH_BYTES, which as findExecutable } from "internal:bun/which";

/** A JS or Python value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

export const version = "1.4.4";
export const revision = "38afee6c84fcf48c0edb2466aa4b27d287a59c30";
export const version_with_sha = `v${version} (${revision.slice(0, 9)})`;
export const argv: string[] = process.argv;
export const env = process.env;
/** The working directory when `Bun` was first read (Bun's lazily cached `top_level_dir`, which `process.chdir` moves). */
export const cwd: string = process.cwd();
export const isMainThread: boolean = workers.context() === null && threading.get_ident() === threading.main_thread().ident;

/** `Bun.which(command, { PATH, cwd })`: the executable's path, or null. */
export function which(command?: unknown, options: unknown = undefined): string | null {
	const bin = command === undefined || command === null ? "" : String(command);
	const opts: Dynamic = options !== null && typeof options === "object" ? options : {};
	if (Buffer.byteLength(bin) >= MAX_PATH_BYTES) throw new Error("bin path is too long");
	const path = opts.PATH !== undefined ? String(opts.PATH) : startupEnv("PATH");
	const dir = opts.cwd !== undefined ? String(opts.cwd) : process.cwd();
	return findExecutable(path, dir, bin);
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
Object.defineProperties(inspect, {
	custom: { value: Symbol.for("nodejs.util.inspect.custom"), writable: true, enumerable: true, configurable: true },
	table: {
		value: function table(data?: unknown, properties?: unknown, options?: unknown): string {
			return bunInspectTable(data, properties, options);
		},
		writable: true,
		enumerable: true,
		configurable: true,
	},
});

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

export { spawn, spawnSync, Terminal };
export const main: unknown = getMain();

const Bun: Dynamic = {};
const value = (writable: boolean, enumerable: boolean, v: unknown) => ({ value: v, writable, enumerable, configurable: false });
const members: [PropertyKey, PropertyDescriptor][] = [
	["argv", value(true, true, argv)],
	["cwd", value(true, false, cwd)],
	["env", value(false, true, env)],
	["gc", value(true, true, gc)],
	["inspect", value(true, true, inspect)],
	["isMainThread", value(false, true, isMainThread)],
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
	["version_with_sha", value(false, false, version_with_sha)],
	["revision", value(false, true, revision)],
	["sleepSync", value(true, true, sleepSync)],
	["spawn", value(true, true, spawn)],
	["spawnSync", value(true, true, spawnSync)],
	["Terminal", value(true, true, Terminal)],
	["unsafe", value(true, true, unsafe)],
	["version", value(false, true, version)],
	["which", value(true, true, which)],
	[Symbol.toStringTag, { value: "Bun", writable: false, enumerable: false, configurable: true }],
];
for (const [key, descriptor] of members) Object.defineProperty(Bun, key, descriptor);

export default Bun;
