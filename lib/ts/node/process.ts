// node:process — the `process` object: argv and the environment, exit and exit codes, the
// stdio streams, timing and resource usage, and the process events, over Python's `sys`,
// `posix`, `time` and `resource` and the JS host (`internal:loop`).
//
// `process.argv` follows `sys.argv` (`[execPath, absolute script path, ...arguments]`),
// rebuilt when `sys.argv` is replaced. `process.execArgv` is the runtime's own options, the
// words of `sys.orig_argv` between the executable and the script (`-c` with its code), as
// Bun's and Node's are, read once at start-up. `process.exit()` emits `exit` and raises
// `SystemExit`, which JS code cannot catch; a program that runs to its end emits `exit`
// through the host's `onExit` hook. `exit`, `beforeExit`, `uncaughtException` and
// `unhandledRejection` listeners install their host hook when added. `process.env` is a
// snapshot of the environment taken on first use; writes of `TZ` also set the process time
// zone, as Bun's do (JSEnvironmentVariableMap.cpp). `memoryUsage()` reports the collector's
// heap (`internal:runtime`'s `memoryUsage`) for the heap figures and the current resident
// set size for `rss`.
//
// The version members report Bun 1.4.4 and the Node 26.3.0 it claims to be, except `title`,
// which defaults to "x2". The credential calls (`setuid`, `setgroups`, …) resolve names
// through Python's `pwd` and `grp`; `execve` replaces the process through `posix`, and
// `reallyExit`, which `exit()` ends with, ends it without emitting `exit`. `report`, `finalization` and `allowedNodeEnvironmentFlags`
// are built on first use; a capture callback (`setUncaughtExceptionCaptureCallback`) takes
// uncaught exceptions ahead of the `uncaughtException` event, as in Node.

import * as builtins from "py:builtins";
import * as operator from "py:_operator";
import * as posix from "py:posix";
import * as sys from "py:sys";
import { memoryUsage as runtimeMemoryUsage } from "internal:runtime";
import * as icu from "internal:icu";
import * as loop from "internal:loop";
import { EventEmitter } from "node:events";
import { codedError, invalidArgType, invalidArgValue, uvException } from "internal:errors";
import * as natives from "internal:modules";
import { cwd as nativeCwd } from "internal:node/path";
import { environmentVariable, getOptionValue, runtimeOptions } from "internal:options";
import { standalone } from "internal:bun/embedded";
import {
	kValidateObjectAllowObjects,
	validateArray,
	validateFunction,
	validateInt32,
	validateInteger,
	validateObject,
	validateString,
	validateUint32,
} from "internal:validators";
import type { Input } from "internal:stdin";
import { writeBytes } from "internal:pyutil";
import type * as Tty from "node:tty";
import { ArrayPrototypeJoin, ArrayPrototypePop, ArrayPrototypePush, ObjectCreate, ObjectDefineProperty, StringPrototypeEndsWith, StringPrototypeIncludes, StringPrototypeSplit, StringPrototypeStartsWith } from "internal:primordials";

/** A JS or Python value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;
type Listener = (...args: Dynamic[]) => unknown;

/** Python's `time`, imported on first use: importing it reads the time zone (`tzset`), which a
 * program that never asks `process` for a clock does not pay for. */
let timeModule: Dynamic;
let clockModule: Dynamic;

/** `internal:mock-clock` (`bun:test`'s fake timers), loaded on first use. */
function clock(): Dynamic {
	return clockModule ??= natives.builtin("internal:mock-clock");
}

/** `path` made absolute against the working directory and normalized, like `path.resolve`. */
function resolvePath(path: string): string {
	const absolute = StringPrototypeStartsWith(path, "/");
	if (
		absolute &&
		!StringPrototypeIncludes(path, "/.") &&
		!StringPrototypeIncludes(path, "//") &&
		(path.length === 1 || !StringPrototypeEndsWith(path, "/"))
	) {
		return path;
	}
	const parts: string[] = [];
	const segments = StringPrototypeSplit(absolute ? path : `${posix.getcwd()}/${path}`, "/");
	for (let index = 0; index < segments.length; index++) {
		const part = segments[index];
		if (part === "" || part === ".") continue;
		if (part === "..") ArrayPrototypePop(parts);
		else ArrayPrototypePush(parts, part);
	}
	return `/${ArrayPrototypeJoin(parts, "/")}`;
}

/**
 * Bun's `applyTZFromString`: a `TZ` value shorter than 32 units becomes the process time zone
 * when ICU knows it (`""` restores the host's zone); anything else leaves the zone alone.
 */
function applyTimeZone(value: string): void {
	if (value.length < 32) icu.setTimeZoneOverride(value);
}

/**
 * The traps of `process.env`'s proxy: only writes and deletes of `TZ` on `process.env` itself
 * differ from the plain snapshot object (the value is stored as a string and applied to the
 * process time zone; a delete restores the host's zone). Reads have no trap.
 */
const envHandler: ProxyHandler<Dynamic> = {
	set(target: Dynamic, key: string | symbol, value: unknown, receiver: unknown): boolean {
		if (key !== "TZ" || receiver !== envCache) return Reflect.set(target, key, value, receiver);
		const text = `${value as string}`;
		const stored = Reflect.set(target, key, text);
		if (stored) applyTimeZone(text);
		return stored;
	},
	defineProperty(target: Dynamic, key: string | symbol, descriptor: PropertyDescriptor): boolean {
		if (key !== "TZ" || !("value" in descriptor)) return Reflect.defineProperty(target, key, descriptor);
		const text = `${descriptor.value as string}`;
		const defined = Reflect.defineProperty(target, key, { ...descriptor, value: text });
		if (defined) applyTimeZone(text);
		return defined;
	},
	deleteProperty(target: Dynamic, key: string | symbol): boolean {
		const deleted = Reflect.deleteProperty(target, key);
		if (deleted && key === "TZ") icu.setTimeZoneOverride("");
		return deleted;
	},
};

/** Text of a Python `bytes` or `str` environment entry. */
function envText(value: Dynamic): string {
	return typeof value === "string" ? value : value.decode("utf-8", "surrogateescape");
}

/** Writes the bytes of `view`: straight to the descriptor under `stream`, else through it. */
function writeView(stream: Dynamic, view: Dynamic): void {
	if (natives.writeStdio(stream, view)) return;
	writeBytes(stream, view);
}

/**
 * `process.stdout` / `process.stderr` off a terminal, where they are no `tty.WriteStream`:
 * writes reach the descriptor under Python's `sys.stdout` / `sys.stderr` (after what that
 * stream holds; through the stream itself when it was replaced) and complete before `write`
 * returns, so the `Writable` state shows nothing buffered (`writableLength` 0, never
 * `writableNeedDrain`) and `end()` finishes at once.
 */
class WriteStream extends EventEmitter {
	fd: number;
	_name: string;
	/** Bun's `writableHighWaterMark` for stdio. */
	readonly writableHighWaterMark = 65536;
	readonly writableObjectMode = false;
	readonly writableLength = 0;
	readonly writableNeedDrain = false;
	readonly writableCorked = 0;
	readonly destroyed = false;
	/** Whether `end()` was called; the stream finishes at once. */
	writableEnded = false;

	constructor(fd: number, name: string) {
		super();
		this.fd = fd;
		this._name = name;
	}

	/** Writes a string (in `encoding`, default UTF-8) or the bytes of a Buffer or typed array. */
	write(chunk: Dynamic, encoding?: Dynamic, callback?: Listener): boolean {
		if (typeof encoding === "function") {
			callback = encoding;
			encoding = undefined;
		}
		// Static reads of the live `sys` attributes: a computed `sys[this._name]` costs a
		// dynamic module lookup per write.
		const stream = this._name === "stdout" ? sys.stdout : sys.stderr;
		if (typeof chunk === "string") {
			if (encoding === undefined || encoding === null || encoding === "utf8" || encoding === "utf-8") {
				// Straight to the descriptor, as Node writes, unless `stream` was replaced.
				if (!natives.writeStdio(stream, chunk)) stream.write(chunk);
			}
			// `node:buffer` loads only when a string is written in another encoding.
			else writeView(stream, natives.builtin("node:buffer").Buffer.from(chunk, encoding));
		} else if (ArrayBuffer.isView(chunk)) {
			writeView(stream, chunk);
		} else {
			throw invalidArgType("chunk", ["string", "Buffer", "TypedArray", "DataView"], chunk);
		}
		if (typeof callback === "function") loop.nextTick(callback);
		return true;
	}

	end(chunk?: Dynamic, encoding?: Dynamic, callback?: Listener): this {
		if (typeof chunk === "function") callback = chunk;
		else if (chunk !== undefined && chunk !== null) this.write(chunk, encoding);
		if (typeof encoding === "function") callback = encoding;
		this.writableEnded = true;
		if (typeof callback === "function") loop.nextTick(callback);
		return this;
	}

	get writable(): boolean {
		return !this.writableEnded;
	}

	get writableFinished(): boolean {
		return this.writableEnded;
	}
}

/** `process.stdout` (`fd` 1) or `process.stderr` (2): a `tty.WriteStream` on a terminal. */
function stdio(fd: number, name: string): WriteStream | Tty.WriteStream {
	return posix.isatty(fd) ? new (natives.builtin("node:tty").WriteStream)(fd) : new WriteStream(fd, name);
}

/** `process.hrtime([previous])`: `[seconds, nanoseconds]` of a monotonic clock (the fake
 * timers' clock while `bun:test` fakes it). */
function hrtime(previous?: [number, number]): [number, number] {
	const mock = clock();
	const [seconds, nanos] = mock.mockClock.active ? mock.mockedHrtime() : builtins.divmod((timeModule ??= builtins.__import__("time")).monotonic_ns(), 1000000000);
	if (previous === undefined) return [seconds, nanos];
	if (!Array.isArray(previous)) throw invalidArgType("time", "Array", previous);
	let s = seconds - previous[0];
	let n = nanos - previous[1];
	if (n < 0) {
		s -= 1;
		n += 1000000000;
	}
	return [s, n];
}

/** `process.hrtime.bigint()`: the monotonic clock in nanoseconds. */
hrtime.bigint = function bigint(): bigint {
	const mock = clock();
	return mock.mockClock.active ? mock.mockedHrtimeBigint() : BigInt((timeModule ??= builtins.__import__("time")).monotonic_ns());
};

let resourceModule: Dynamic;

/** `getrusage` of the process, or of the calling thread when `thread` and the platform has `RUSAGE_THREAD`. */
function rusage(thread = false): Dynamic {
	if (resourceModule === undefined) resourceModule = builtins.__import__("resource");
	const self = resourceModule.RUSAGE_SELF;
	return resourceModule.getrusage(thread ? builtins.getattr(resourceModule, "RUSAGE_THREAD", self) : self);
}

/** `[rss, heapTotal, heapUsed, external]` in bytes, `rss` the current resident set size, or
 * the peak where the platform cannot tell the current one. */
function memoryFigures(): [number, number, number, number] {
	const figures = runtimeMemoryUsage();
	if (figures[0] === 0) {
		const peak = rusage().ru_maxrss;
		figures[0] = sys.platform === "darwin" ? peak : peak * 1024;
	}
	return figures;
}

function platformName(): string {
	const name: string = sys.platform;
	if (StringPrototypeStartsWith(name, "linux")) return "linux";
	if (StringPrototypeStartsWith(name, "freebsd")) return "freebsd";
	return name;
}

function archName(): string {
	const machine = String(posix.uname().machine);
	switch (machine) {
		case "x86_64":
		case "amd64":
			return "x64";
		case "aarch64":
		case "arm64":
			return "arm64";
		case "i386":
		case "i686":
			return "ia32";
		default:
			return machine;
	}
}

/** The exit code `code` (an integer, an integer string, `undefined` or `null`) as a number. */
function exitStatus(code: Dynamic): number {
	return code === undefined || code === null ? 0 : Number(code) | 0;
}

let argvCache: string[] | undefined;
let argvSource: Dynamic;
let stdinCache: Input | undefined;
let stdoutCache: WriteStream | Tty.WriteStream | undefined;
let stderrCache: WriteStream | Tty.WriteStream | undefined;
let envCache: Dynamic;
let configCache: Dynamic;
let featuresCache: Dynamic;
/** `process.versions`, built on first use. */
let versionsCache: Dynamic;
let releaseCache: Dynamic;
let reportCache: Dynamic;
let finalizationCache: Dynamic;
let environmentFlagsCache: Set<string> | undefined;
let exitCode: Dynamic;
let exiting = false;
/** `process.title`. */
let title = standalone ? String(sys.executable) : "x2";
if (standalone) {
	for (let i = 0; i < standalone.execArgv.length; i++) {
		const arg = standalone.execArgv[i];
		if (arg.startsWith("--title=")) title = arg.slice(8);
		else if (arg === "--title" && i + 1 < standalone.execArgv.length) title = standalone.execArgv[++i];
	}
}
/** Whether the IPC channel `setupChannel` opened is still connected. */
let ipcConnected = false;
/** The `setUncaughtExceptionCaptureCallback` callback, which takes uncaught exceptions ahead of the event. */
let captureCallback: Listener | null = null;
/** Whether `execve` has emitted its `ExperimentalWarning`. */
let execveWarned = false;
/** Whether the default `warning` listener has printed its `--trace-warnings` hint. */
let traceWarningHelperShown = false;
/** The codes and names `--disable-warning` silences (a null-prototype record), read on the
 * first warning. */
let disableWarningSet: Record<string, true> | undefined;
/** The descriptor of the `--redirect-warnings` file, opened on the first warning. */
let warningFd: number | undefined;

/** Closes the `--redirect-warnings` file at exit. */
function closeFdOnExit(): void {
	try {
		natives.builtin("node:fs").closeSync(warningFd);
	} catch {
		// Continue regardless of error.
	}
}

/**
 * Node's `writeToFile`: appends `message` to the `--redirect-warnings` file `file`, opened
 * for appending on first use; stderr when it cannot be opened or written.
 */
function writeToFile(file: string, message: string): void {
	const fs = natives.builtin("node:fs");
	if (warningFd === undefined) {
		try {
			warningFd = fs.openSync(file, "a");
		} catch {
			sys.stderr.write(`${message}\n`);
			return;
		}
		process.on("exit", closeFdOnExit);
	}
	fs.appendFile(warningFd, `${message}\n`, (error: unknown) => {
		if (error) sys.stderr.write(`${message}\n`);
	});
}

/** `path.basename(argv0, ".exe")`, scanned by index (a warning may print after a program
 * replaced the string methods). */
function commandName(argv0: string): string {
	let start = 0;
	for (let i = 0; i < argv0.length; i++) if (argv0[i] === "/") start = i + 1;
	let end = argv0.length;
	if (end - start > 4 && argv0[end - 4] === "." && argv0[end - 3] === "e" && argv0[end - 2] === "x" && argv0[end - 1] === "e") {
		end -= 4;
	}
	let name = "";
	for (let i = start; i < end; i++) name += argv0[i];
	return name;
}

/** Node's `createWarningObject`: an `Error` named `type`, its stack starting below `ctor`. */
function createWarningObject(warning: string, type: Dynamic, code: Dynamic, ctor: Dynamic, detail: Dynamic): Dynamic {
	const error: Dynamic = new Error(warning);
	error.name = String(type || "Warning");
	if (code !== undefined) error.code = code;
	if (detail !== undefined) error.detail = detail;
	Error.captureStackTrace(error, ctor || process.emitWarning);
	return error;
}

/**
 * Node's default `warning` listener (`onWarning`): `(node:PID) [code] Name: message` on
 * stderr (or appended to the `--redirect-warnings` file), the stack with `--trace-warnings`
 * (or `--trace-deprecation` for deprecations), the detail, and once per process a hint
 * naming the flag that adds the stack. A code or name `--disable-warning` lists prints
 * nothing.
 */
function onWarning(warning: Dynamic): void {
	if (disableWarningSet === undefined) {
		const disabled: string[] = getOptionValue("--disable-warning");
		disableWarningSet = ObjectCreate(null) as Record<string, true>;
		for (let i = 0; i < disabled.length; i++) disableWarningSet[disabled[i]] = true;
	}
	if ((warning?.code && disableWarningSet[warning.code] === true) || (warning?.name && disableWarningSet[warning.name] === true)) {
		return;
	}
	if (!(warning instanceof Error)) return;
	const isDeprecation = (warning as Dynamic).name === "DeprecationWarning";
	const options: Dynamic = process;
	if (isDeprecation && options.noDeprecation) return;
	const trace = options.traceProcessWarnings || (isDeprecation && options.traceDeprecation);
	let message = `(${process.release.name}:${process.pid}) `;
	if ((warning as Dynamic).code) message += `[${(warning as Dynamic).code}] `;
	if (trace && warning.stack) {
		message += `${warning.stack}`;
	} else {
		message += typeof warning.toString === "function" ? `${warning.toString()}` : Error.prototype.toString.call(warning);
	}
	if (typeof (warning as Dynamic).detail === "string") message += `\n${(warning as Dynamic).detail}`;
	if (!trace && !traceWarningHelperShown) {
		const flag = isDeprecation ? "--trace-deprecation" : "--trace-warnings";
		message += `\n(Use \`${commandName(String(process.argv0 || "node"))} ${flag} ...\` to show where the warning was created)`;
		traceWarningHelperShown = true;
	}
	const warningFile: string = getOptionValue("--redirect-warnings");
	if (warningFile) {
		writeToFile(warningFile, message);
		return;
	}
	sys.stderr.write(`${message}\n`);
}

/** The Node version Bun 1.4.4 reports, without the `v`. */
const NODE_VERSION = "26.3.0";
/** `Bun.version` and `Bun.revision` (internal:bun/bun), repeated because that module loads most of Bun's API. */
const BUN_VERSION = "1.4.4";
const BUN_REVISION = "38afee6c84fcf48c0edb2466aa4b27d287a59c30";

let pwdModule: Dynamic;
let grpModule: Dynamic;

/**
 * The user (`kind` "User", through `pwd`) or group (`kind` "Group", through `grp`) id `id`
 * names: a uint32, or a name, which must exist (`ERR_UNKNOWN_CREDENTIAL`).
 */
function credentialId(id: unknown, name: string, kind: "User" | "Group"): number {
	if (typeof id === "number") {
		validateUint32(id, name);
		return id;
	}
	if (typeof id !== "string") throw invalidArgType(name, "of type number or string", id);
	try {
		if (kind === "User") return (pwdModule ??= builtins.__import__("pwd")).getpwnam(id).pw_uid;
		return (grpModule ??= builtins.__import__("grp")).getgrnam(id).gr_gid;
	} catch {
		throw codedError("ERR_UNKNOWN_CREDENTIAL", `${kind} identifier does not exist: ${id}`);
	}
}

/**
 * Bun's error for a credential call that raised the Python `OSError` `e`: a `SystemError`
 * named `${syscall}() failed: ${code}: ${strerror}` with the positive errno. Anything else is
 * returned unchanged.
 */
function credentialError(e: Dynamic, syscall: string): unknown {
	if (!(e instanceof builtins.OSError)) return e;
	const name = builtins.__import__("errno").errorcode[e.errno];
	const code = typeof name === "string" ? name : "UNKNOWN";
	const err: Dynamic = new Error(`${syscall}() failed: ${code}: ${posix.strerror(e.errno)}`);
	Object.defineProperty(err, "name", { value: "SystemError", writable: true, configurable: true });
	err.syscall = syscall;
	err.errno = e.errno;
	err.code = code;
	return err;
}

/**
 * `posix[syscall](id)` for `setuid`, `setgid`, `seteuid` and `setegid`, with `id` resolved as
 * `credentialId` does; a numeric `id` must be a non-negative int32, as in Bun.
 */
function setCredential(syscall: string, id: unknown, kind: "User" | "Group"): void {
	if (typeof id === "number") validateInt32(id, "id", 0);
	const value = credentialId(id, "id", kind);
	try {
		posix[syscall](value);
	} catch (e) {
		throw credentialError(e, syscall);
	}
}

/** Flushes Python's stdout and stderr before the process image goes away; a closed or broken stream is skipped. */
function flushStdio(): void {
	for (const stream of [sys.stdout, sys.stderr]) {
		try {
			stream?.flush();
		} catch {
			// Nothing more can be written to it.
		}
	}
}

/** The first line of the text file `path`, trimmed, or `undefined` when it cannot be read. */
function readFirstLine(path: string): string | undefined {
	try {
		const file = builtins.open(path, "r");
		try {
			return String(file.readline()).trim();
		} finally {
			file.close();
		}
	} catch {
		return undefined;
	}
}

/** The cgroup memory limit in bytes (libuv's `uv_get_constrained_memory`): 0 when there is none, and off Linux. */
function cgroupMemoryLimit(): number {
	if (!sys.platform.startsWith("linux")) return 0;
	const bytes = Number(readFirstLine("/sys/fs/cgroup/memory.max") ?? readFirstLine("/sys/fs/cgroup/memory/memory.limit_in_bytes"));
	// cgroup v2 says `max` for no limit; v1 reports a page-rounded INT64_MAX.
	return Number.isFinite(bytes) && bytes > 0 && bytes < 2 ** 62 ? bytes : 0;
}

/** `process.report.getReport(err)`: the diagnostic report, with the keys Bun's has. */
function diagnosticReport(err?: Dynamic): Dynamic {
	const os = natives.builtin("node:os");
	const usage = rusage();
	const uname = posix.uname();
	const now = new Date();
	const cpus = os.cpus();
	const networkInterfaces: Dynamic[] = [];
	const interfaces = os.networkInterfaces();
	for (const name in interfaces) {
		for (const address of interfaces[name]) networkInterfaces.push({ name, ...address });
	}
	const source: Dynamic = err ?? codedError("ERR_SYNTHETIC", "JavaScript Callstack");
	const stack: string[] = [];
	for (const line of String(source.stack ?? "").split("\n")) {
		if (line.trimStart().startsWith("at ")) stack.push(line.trim());
	}
	const [rss, heapTotal, heapUsed] = memoryFigures();
	const cpu = {
		userCpuSeconds: usage.ru_utime,
		kernelCpuSeconds: usage.ru_stime,
		fsActivity: { reads: usage.ru_inblock, writes: usage.ru_oublock },
	};
	return {
		header: {
			reportVersion: 3,
			event: "JavaScript API",
			trigger: "GetReport",
			filename: null,
			dumpEventTime: String(now.getTime()),
			dumpEventTimeStamp: now.toISOString(),
			processId: process.pid,
			threadId: 0,
			cwd: process.cwd(),
			commandLine: process.argv,
			nodejsVersion: NODE_VERSION,
			wordSize: 64,
			arch: process.arch,
			platform: process.platform,
			componentVersions: process.versions,
			release: process.release,
			osName: uname.sysname,
			osRelease: uname.release,
			osVersion: uname.version,
			osMachine: uname.machine,
			host: uname.nodename,
			cpus,
			networkInterfaces,
		},
		javascriptStack: {
			message: `${source.name ?? "Error"}${source.code === undefined ? "" : ` [${source.code}]`}: ${source.message}`,
			stack,
			errorProperties: source.code === undefined ? {} : { code: source.code },
		},
		javascriptHeap: { totalMemory: heapTotal, usedMemory: heapUsed, availableMemory: process.availableMemory() },
		nativeStack: [],
		resourceUsage: {
			...cpu,
			rss,
			maxRss: process.resourceUsage().maxRSS * 1024,
			pageFaults: { IORequired: usage.ru_majflt, IONotRequired: usage.ru_minflt },
		},
		uvthreadResourceUsage: cpu,
		libuv: [],
		workers: [],
		environmentVariables: { ...process.env },
		userLimits: {},
		sharedObjects: [],
		cpus,
		networkInterfaces,
	};
}

/**
 * `process.finalization` (Node's lib/internal/process/finalization.js): `register(obj, fn)`
 * calls `fn(obj, "exit")` on `exit`, and `registerBeforeExit(obj, fn)` calls
 * `fn(obj, "beforeExit")` on `beforeExit`, while `obj` is still alive; `unregister(obj)`
 * forgets it. Entries hold `obj` weakly and leave once it is collected.
 */
function createFinalization(): Dynamic {
	type Entry = { ref: WeakRef<object>; fn: Listener };
	const entries: { [event: string]: Entry[] } = { exit: [], beforeExit: [] };
	const run = (event: string) => {
		for (const entry of entries[event]) {
			const obj = entry.ref.deref();
			if (obj !== undefined) entry.fn(obj, event);
		}
		uninstall(event);
	};
	const listeners: { [event: string]: Listener } = { exit: () => run("exit"), beforeExit: () => run("beforeExit") };
	function uninstall(event: string): void {
		entries[event] = [];
		process.removeListener(event, listeners[event]);
	}
	const registry = new FinalizationRegistry((entry: Entry) => {
		for (const event in entries) {
			const index = entries[event].indexOf(entry);
			if (index === -1) continue;
			entries[event].splice(index, 1);
			if (entries[event].length === 0) uninstall(event);
		}
	});
	function add(event: string, obj: object, fn: Listener): void {
		validateObject(obj, "obj", kValidateObjectAllowObjects);
		validateFunction(fn, "fn");
		if (entries[event].length === 0) process.on(event, listeners[event]);
		const entry = { ref: new WeakRef(obj), fn };
		registry.register(obj, entry, obj);
		entries[event].push(entry);
	}
	return {
		register(obj: object, fn: Listener): void {
			add("exit", obj, fn);
		},
		registerBeforeExit(obj: object, fn: Listener): void {
			add("beforeExit", obj, fn);
		},
		unregister(obj: object): void {
			validateObject(obj, "obj", kValidateObjectAllowObjects);
			registry.unregister(obj);
			for (const event in entries) {
				entries[event] = entries[event].filter((entry) => {
					const held = entry.ref.deref();
					return held !== undefined && held !== obj;
				});
				if (entries[event].length === 0) uninstall(event);
			}
		},
	};
}

/** The host's `onExit` hook: emits `exit` for a program that ran to its end. */
function onExit(code: number): number {
	if (exiting) return code;
	exiting = true;
	if (code !== 0) exitCode = code;
	try {
		process.emit("exit", exitStatus(exitCode));
	} finally {
		exiting = false;
	}
	return exitStatus(exitCode);
}

/** The host's uncaught-exception hook: the capture callback, else the `uncaughtException` listeners. */
function onUncaughtException(err: unknown): void {
	if (captureCallback !== null) {
		captureCallback(err);
		return;
	}
	if (process.listenerCount("uncaughtException") === 0) throw err;
	process.emit("uncaughtException", err, "uncaughtException");
}

function onUnhandledRejection(reason: unknown, promise: unknown): boolean {
	if (process.listenerCount("unhandledRejection") === 0) return false;
	process.emit("unhandledRejection", reason, promise);
	return true;
}

// Python's signal bridge wakes the VM and runs this handler at a safe point, not in
// the POSIX signal handler. Dispatch on the next loop turn, outside the interrupted frame.
const signalHandlers = new Map<string, { number: number; previous: unknown }>();
let signalModule: Dynamic;
function subscribeSignal(event: string): void {
	if (signalHandlers.has(event)) return;
	const signal = signalModule ??= builtins.__import__("_signal");
	const number = builtins.getattr(signal, event, null);
	if (typeof number !== "number" || event === "SIGKILL" || event === "SIGSTOP") return;
	const threading = natives.builtin("py:threading");
	if (threading.current_thread() !== threading.main_thread()) return;
	const previous = signal.signal(number, () => loop.callSoon(() => process.emit(event, event, number)));
	signalHandlers.set(event, { number, previous });
}

function unsubscribeSignal(event: string): void {
	const saved = signalHandlers.get(event);
	if (!saved || process.listenerCount(event) !== 0) return;
	signalModule.signal(saved.number, saved.previous);
	signalHandlers.delete(event);
}

/** Connects the host hook behind process event `type`, once it has a listener. */
function installHook(type: unknown): void {
	switch (type) {
		case "exit":
			loop.onExit(onExit);
			break;
		case "beforeExit":
			loop.onIdle(() => process.emit("beforeExit", exitStatus(exitCode)));
			break;
		case "uncaughtException":
			loop.setUncaughtHandler(onUncaughtException);
			break;
		case "unhandledRejection":
			loop.setUnhandledRejectionHandler(onUnhandledRejection);
			break;
		default:
			if (typeof type === "string" && /^SIG[A-Z0-9]+$/.test(type)) subscribeSignal(type);
	}
}

class Process extends EventEmitter {
	platform: string;
	arch: string;
	pid: number;
	execPath: string;
	execArgv: string[];
	nextTick: (callback: Listener, ...args: Dynamic[]) => void;
	hrtime: Dynamic;
	declare mainModule: Dynamic;
	declare stdin: Input;
	declare stdout: WriteStream | Tty.WriteStream;
	declare stderr: WriteStream | Tty.WriteStream;
	/** The Node version Bun reports (`v26.3.0`). */
	version: string;
	/** Bun's source revision (`Bun.revision`). */
	revision: string;
	/** Always true: the runtime presents itself as Bun. */
	isBun: boolean;
	/** Always false: this is not a browser. */
	browser: boolean;
	/** Sends a message over the IPC channel; `undefined` without one (`setupChannel`). */
	send: Dynamic;
	/** Closes the IPC channel; `undefined` without one (`setupChannel`). */
	disconnect: Dynamic;
	/** The IPC channel's handle; `undefined` without one (`setupChannel`). */
	channel: Dynamic;
	/** Node's list of loaded internal modules. */
	moduleLoadList: string[];

	constructor() {
		super();
		this.version = `v${NODE_VERSION}`;
		this.revision = BUN_REVISION;
		this.isBun = true;
		this.browser = false;
		this.send = undefined;
		this.disconnect = undefined;
		this.channel = undefined;
		this.moduleLoadList = natives.moduleLoadList();
		this.platform = platformName();
		this.arch = archName();
		this.pid = posix.getpid();
		this.execPath = sys.executable;
		this.execArgv = standalone?.execArgv ?? runtimeOptions();
		// Node sets each switch's property only when its flag is given.
		const self: Dynamic = this;
		if (getOptionValue("--no-deprecation")) self.noDeprecation = true;
		if (getOptionValue("--throw-deprecation")) self.throwDeprecation = true;
		if (getOptionValue("--trace-deprecation")) self.traceDeprecation = true;
		if (getOptionValue("--trace-warnings")) self.traceProcessWarnings = true;
		if (getOptionValue("--no-warnings")) {
			self.noProcessWarnings = true;
		} else if (environmentVariable("NODE_NO_WARNINGS") !== "1") {
			super.on("warning", onWarning);
		}
		this.nextTick = loop.nextTick;
		this.hrtime = hrtime;
		// CommonJS entry metadata is an own property, but the module need not exist yet.
		ObjectDefineProperty(this, "mainModule", {
			configurable: true,
			enumerable: true,
			get() {
				const filename: string | undefined = natives.pendingMainFile();
				if (filename === undefined) return natives.mainModule();
				return natives.builtin("internal:cjs").ensureMainModule(filename);
			},
			set(value: Dynamic) {
				natives.setMainModule(value);
			},
		});
		// Node's own getters: each stream is made on first read, after process and the
		// stream library are initialized, and only then loads its modules.
		ObjectDefineProperty(this, "stdin", {
			configurable: true,
			enumerable: true,
			get: () => stdinCache ??= natives.builtin("internal:stdin").createStdin(),
		});
		ObjectDefineProperty(this, "stdout", {
			configurable: true,
			enumerable: true,
			get: () => stdoutCache ??= stdio(1, "stdout"),
		});
		ObjectDefineProperty(this, "stderr", {
			configurable: true,
			enumerable: true,
			get: () => stderrCache ??= stdio(2, "stderr"),
		});
	}

	/** `[execPath, absolute script path, ...arguments]`, following `sys.argv`. */
	get argv(): string[] {
		const source = sys.argv;
		if (argvCache === undefined || argvSource !== source) {
			argvSource = source;
			const length: number = source.length;
			const script: string = length > 0 ? source[0] : "";
			const out = [standalone ? "bun" : this.execPath];
			if (script !== "" && script !== "-c" && script !== "-m" && script !== "-") ArrayPrototypePush(out, resolvePath(script));
			for (let i = 1; i < length; i++) ArrayPrototypePush(out, source[i]);
			argvCache = out;
		}
		return argvCache;
	}

	set argv(value: string[]) {
		argvSource = sys.argv;
		argvCache = value;
	}

	get argv0(): string {
		const original = sys.orig_argv;
		return original.length > 0 ? original[0] : this.execPath;
	}

	/** The environment as an object of strings (a snapshot taken on first use). */
	get env(): Dynamic {
		if (envCache === undefined) envCache = new Proxy(natives.environment(posix.environ, builtins.list), envHandler);
		return envCache;
	}

	set env(value: Dynamic) {
		envCache = value;
	}

	/** Component versions, as Bun reports them (built on first use). */
	get versions(): Dynamic {
		if (versionsCache === undefined) {
			const [icuVersion, unicodeVersion]: string[] = icu.versions();
			versionsCache = { node: NODE_VERSION, bun: BUN_VERSION, icu: icuVersion, unicode: unicodeVersion };
		}
		return versionsCache;
	}

	/** The release metadata Bun reports: its own download for this platform, Node's headers. */
	get release(): Dynamic {
		if (releaseCache === undefined) {
			const os = this.platform === "win32" ? "windows" : this.platform;
			const arch = this.arch === "arm64" ? "aarch64" : this.arch;
			releaseCache = {
				name: "node",
				sourceUrl: `https://github.com/oven-sh/bun/releases/download/bun-v${BUN_VERSION}/bun-${os}-${arch}.zip`,
				headersUrl: `https://nodejs.org/download/release/v${NODE_VERSION}/node-v${NODE_VERSION}-headers.tar.gz`,
			};
		}
		return releaseCache;
	}

	/** The process title: "x2" until assigned (Bun says "bun"). */
	get title(): string {
		return title;
	}

	set title(value: string) {
		title = String(value);
	}

	/** The inspector's port: Node's default, 9229 (x2 has no inspector). */
	get debugPort(): number {
		return 9229;
	}

	/** Whether the IPC channel is connected: false without one. */
	get connected(): boolean {
		return ipcConnected;
	}

	/** The Node CLI flags NODE_OPTIONS may carry, as Bun lists them; built on first use. */
	get allowedNodeEnvironmentFlags(): Set<string> {
		environmentFlagsCache ??= new Set([
			"--conditions",
			"--diagnostic-dir",
			"--disable-warning",
			"--dns-result-order",
			"--enable-source-maps",
			"--import",
			"--inspect",
			"--inspect-brk",
			"--inspect-port",
			"--max-http-header-size",
			"--no-addons",
			"--no-deprecation",
			"--no-warnings",
			"--pending-deprecation",
			"--perf-basic-prof",
			"--perf-basic-prof-only-functions",
			"--perf-prof",
			"--perf-prof-unwinding-info",
			"--preserve-symlinks",
			"--preserve-symlinks-main",
			"--redirect-warnings",
			"--require",
			"-r",
			"--stack-trace-limit",
			"--throw-deprecation",
			"--title",
			"--trace-deprecation",
			"--trace-warnings",
			"--use-bundled-ca",
			"--use-openssl-ca",
			"--use-system-ca",
			"--zero-fill-buffers",
		]);
		return environmentFlagsCache;
	}

	/** Node's diagnostic report API with Bun's keys; `writeReport()` writes nothing and returns "". */
	get report(): Dynamic {
		reportCache ??= {
			compact: false,
			directory: "",
			filename: "",
			getReport: diagnosticReport,
			reportOnFatalError: false,
			reportOnSignal: false,
			reportOnUncaughtException: false,
			excludeEnv: false,
			writeReport(_file?: string): string {
				return "";
			},
		};
		return reportCache;
	}

	/** Exit-time callbacks for objects that are still alive (`createFinalization`); built on first use. */
	get finalization(): Dynamic {
		return finalizationCache ??= createFinalization();
	}

	get ppid(): number {
		return posix.getppid();
	}

	/** The runtime's features (`process.features`). */
	get features(): Dynamic {
		featuresCache ??= Object.freeze({
			inspector: false,
			debug: false,
			uv: true,
			ipv6: true,
			tls_alpn: true,
			tls_sni: true,
			tls_ocsp: true,
			tls: true,
			cached_builtins: true,
			require_module: true,
			quic: false,
			typescript: "transform",
		});
		return featuresCache;
	}

	/** The build configuration (`process.config`), as Bun reports it; built on first use. */
	get config(): Dynamic {
		if (configCache === undefined) {
			const arch = this.arch;
			configCache = Object.freeze({
				target_defaults: Object.freeze({}),
				variables: Object.freeze({
					v8_enable_i18n_support: 1,
					node_module_version: 147,
					napi_build_version: 10,
					node_byteorder: "little",
					host_arch: arch,
					target_arch: arch,
					asan: 0,
				}),
			});
		}
		return configCache;
	}

	/** The exit code of a program that ends normally or calls `exit()` without one. */
	get exitCode(): Dynamic {
		return exitCode;
	}

	set exitCode(code: Dynamic) {
		if (code !== undefined && code !== null) {
			if (typeof code === "string" && /^-?\d+$/.test(code)) validateInteger(Number(code), "code");
			else validateInteger(code, "code");
		}
		exitCode = code;
		loop.setExitCode(exitStatus(code));
	}

	/**
	 * Emits `exit` and ends the program with `code` (default `process.exitCode`, else 0)
	 * through `process.reallyExit`, read when called as Node and Bun do, so a replacement
	 * installed over it sees every exit.
	 */
	exit(code?: Dynamic): never {
		if (code !== undefined) this.exitCode = code;
		if (!exiting) {
			exiting = true;
			try {
				this.emit("exit", exitStatus(exitCode));
			} finally {
				exiting = false;
			}
		}
		return this.reallyExit(exitStatus(exitCode));
	}

	abort(): never {
		return posix.abort();
	}

	cwd(): string {
		return nativeCwd();
	}

	chdir(directory: string): void {
		try {
			posix.chdir(directory);
		} catch (e) {
			uvException(e, "chdir", posix.getcwd(), directory);
		}
	}

	/** Loads the Node-API addon at `filename` into `module.exports` (`internal:napi`). */
	dlopen(...args: Dynamic[]): void {
		natives.builtin("internal:napi").dlopen(...args);
	}

	umask(mask?: number): number {
		if (mask === undefined) {
			const current = posix.umask(0);
			posix.umask(current);
			return current;
		}
		return posix.umask(mask);
	}

	/** Seconds since the runtime started (of the fake timers' clock while `bun:test` fakes it). */
	uptime(): number {
		const mock = clock();
		return (mock.mockClock.active ? mock.mockedPerformanceNow() : loop.now()) / 1000;
	}

	/** User and system CPU time in microseconds, since `previous` when given. */
	cpuUsage(previous?: { user: number; system: number }): { user: number; system: number } {
		const usage = rusage();
		const user = Math.round(usage.ru_utime * 1e6);
		const system = Math.round(usage.ru_stime * 1e6);
		if (previous === undefined) return { user, system };
		return { user: user - previous.user, system: system - previous.system };
	}

	memoryUsage(): { rss: number; heapTotal: number; heapUsed: number; external: number; arrayBuffers: number } {
		const [rss, heapTotal, heapUsed, external] = memoryFigures();
		return { rss, heapTotal, heapUsed, external, arrayBuffers: 0 };
	}

	getuid(): number {
		return posix.getuid();
	}

	geteuid(): number {
		return posix.geteuid();
	}

	getgid(): number {
		return posix.getgid();
	}

	getegid(): number {
		return posix.getegid();
	}

	/** The supplementary group ids, plus the effective group id when they lack it (as Node lists them). */
	getgroups(): number[] {
		const groups: number[] = [];
		for (const group of posix.getgroups()) groups.push(group);
		const egid: number = posix.getegid();
		if (!groups.includes(egid)) groups.push(egid);
		return groups;
	}

	/** Sets the supplementary group ids; entries are ids or group names. */
	setgroups(groups: (number | string)[]): void {
		validateArray(groups, "groups");
		const ids: number[] = [];
		for (let i = 0; i < groups.length; i++) ids.push(credentialId(groups[i], `groups[${i}]`, "Group"));
		try {
			posix.setgroups(builtins.list(ids));
		} catch (e) {
			throw credentialError(e, "setgroups");
		}
	}

	/** Sets the group access list to `user`'s groups (from the group database) plus `extraGroup`. */
	initgroups(user: number | string, extraGroup: number | string): void {
		if (typeof user !== "number" && typeof user !== "string") throw invalidArgType("user", ["number", "string"], user);
		if (typeof extraGroup !== "number" && typeof extraGroup !== "string") {
			throw invalidArgType("extraGroup", ["number", "string"], extraGroup);
		}
		let name = user;
		if (typeof user === "number") {
			validateUint32(user, "user");
			try {
				name = (pwdModule ??= builtins.__import__("pwd")).getpwuid(user).pw_name;
			} catch {
				throw codedError("ERR_UNKNOWN_CREDENTIAL", `User identifier does not exist: ${user}`);
			}
		} else {
			credentialId(user, "user", "User");
		}
		const gid = credentialId(extraGroup, "extraGroup", "Group");
		try {
			posix.initgroups(name, gid);
		} catch (e) {
			throw credentialError(e, "initgroups");
		}
	}

	/** Sets the user id; `id` is a number or a user name. */
	setuid(id: number | string): void {
		setCredential("setuid", id, "User");
	}

	/** Sets the group id; `id` is a number or a group name. */
	setgid(id: number | string): void {
		setCredential("setgid", id, "Group");
	}

	/** Sets the effective user id; `id` is a number or a user name. */
	seteuid(id: number | string): void {
		setCredential("seteuid", id, "User");
	}

	/** Sets the effective group id; `id` is a number or a group name. */
	setegid(id: number | string): void {
		setCredential("setegid", id, "Group");
	}

	/**
	 * Replaces the process image with `execPath`, given `args` as its argv (`argv[0]` included)
	 * and `env` (default `process.env`), without emitting `exit`. Experimental in Node: the first
	 * call emits an `ExperimentalWarning`.
	 */
	execve(execPath: string, args?: string[], env?: Dynamic): never {
		if (!execveWarned) {
			execveWarned = true;
			this.emitWarning("process.execve is an experimental feature and might change at any time", "ExperimentalWarning");
		}
		validateString(execPath, "execPath");
		const argv = args ?? [];
		validateArray(argv, "args");
		for (let i = 0; i < argv.length; i++) {
			const arg = argv[i];
			if (typeof arg !== "string" || arg.includes("\u0000")) {
				throw invalidArgValue(`args[${i}]`, arg, "must be a string without null bytes");
			}
		}
		const source = env ?? this.env;
		validateObject(source, "env");
		const environment = builtins.dict();
		for (const key in source) {
			const value = source[key];
			if (typeof value !== "string" || key.includes("\u0000") || value.includes("\u0000")) {
				throw invalidArgValue("env", source, "must be an object with string keys and values without null bytes");
			}
			operator.setitem(environment, key, value);
		}
		flushStdio();
		try {
			// Python refuses an empty argv, which execve(2) itself allows; the program name stands in.
			return posix.execve(execPath, builtins.list(argv.length > 0 ? argv : [execPath]), environment);
		} catch (e) {
			return uvException(e, "execve", execPath);
		}
	}

	/**
	 * Ends the program with `code` (truncated to 8 bits by the OS), running no `exit`
	 * listener: `SystemExit` unwinds to the host, which still flushes the streams and writes
	 * `--cpu-prof` profiles.
	 */
	reallyExit(code?: Dynamic): never {
		return sys.exit(exitStatus(code));
	}

	/** The memory the process may still use in bytes: what is left under a cgroup limit, else the free physical memory. */
	availableMemory(): number {
		const limit = cgroupMemoryLimit();
		if (limit > 0) {
			const used = Number(readFirstLine("/sys/fs/cgroup/memory.current") ?? readFirstLine("/sys/fs/cgroup/memory/memory.usage_in_bytes"));
			if (Number.isFinite(used)) return Math.max(limit - used, 0);
		}
		const pages = operator.contains(posix.sysconf_names, "SC_AVPHYS_PAGES") ? "SC_AVPHYS_PAGES" : "SC_PHYS_PAGES";
		return posix.sysconf(pages) * posix.sysconf("SC_PAGE_SIZE");
	}

	/** The cgroup memory limit in bytes; 0 when there is none, and on macOS, as in Node. */
	constrainedMemory(): number {
		return cgroupMemoryLimit();
	}

	/** Node's `getrusage` summary: CPU times in microseconds, `maxRSS` in kilobytes, the rest as counts. */
	resourceUsage(): Dynamic {
		const usage = rusage();
		return {
			userCPUTime: Math.round(usage.ru_utime * 1e6),
			systemCPUTime: Math.round(usage.ru_stime * 1e6),
			// libuv reports kilobytes; macOS counts bytes.
			maxRSS: sys.platform === "darwin" ? Math.trunc(usage.ru_maxrss / 1024) : usage.ru_maxrss,
			sharedMemorySize: usage.ru_ixrss,
			unsharedDataSize: usage.ru_idrss,
			unsharedStackSize: usage.ru_isrss,
			minorPageFault: usage.ru_minflt,
			majorPageFault: usage.ru_majflt,
			swappedOut: usage.ru_nswap,
			fsRead: usage.ru_inblock,
			fsWrite: usage.ru_oublock,
			ipcSent: usage.ru_msgsnd,
			ipcReceived: usage.ru_msgrcv,
			signalsCount: usage.ru_nsignals,
			voluntaryContextSwitches: usage.ru_nvcsw,
			involuntaryContextSwitches: usage.ru_nivcsw,
		};
	}

	/**
	 * The calling thread's user and system CPU time in microseconds, since `previous` when given;
	 * the whole process's where the platform has no per-thread usage (macOS).
	 */
	threadCpuUsage(previous?: { user: number; system: number }): { user: number; system: number } {
		if (previous !== undefined) validateObject(previous, "prevValue");
		const usage = rusage(true);
		const user = Math.round(usage.ru_utime * 1e6);
		const system = Math.round(usage.ru_stime * 1e6);
		if (previous === undefined) return { user, system };
		return { user: user - previous.user, system: system - previous.system };
	}

	/** The kinds of the resources keeping the event loop alive: x2 reports none. */
	getActiveResourcesInfo(): string[] {
		return [];
	}

	/**
	 * The builtin module `id` names (`fs`, `node:fs`, `bun:sqlite`), as `require` returns it,
	 * or `undefined` when `id` is not a builtin.
	 */
	getBuiltinModule(id: string): Dynamic {
		validateString(id, "moduleName");
		if (!natives.isBuiltin(id)) return undefined;
		const found: string | [Dynamic] | null = natives.resolveRequire(id, "", true);
		// A builtin name Bun keeps for an npm package x2 lacks resolves to the package instead.
		if (typeof found !== "string" || found.startsWith("/")) return undefined;
		return natives.builtin(found);
	}

	/** Node's deprecated internal bindings: an empty object for every name. */
	binding(_name: string): Dynamic {
		return {};
	}

	/**
	 * Throws an `ERR_ASSERTION` error (`message`, default "assertion error") when `value` is
	 * falsy. `message` is a rest parameter so that `length` is 1, as Bun's.
	 */
	assert(value: unknown, ...message: string[]): void {
		if (!value) throw codedError("ERR_ASSERTION", message[0] ?? "assertion error");
	}

	/** Whether `setUncaughtExceptionCaptureCallback` installed a callback. */
	hasUncaughtExceptionCaptureCallback(): boolean {
		return captureCallback !== null;
	}

	/**
	 * Makes `fn` receive uncaught exceptions instead of the `uncaughtException` event; `null`
	 * removes it. Setting a second callback throws, as in Node.
	 */
	setUncaughtExceptionCaptureCallback(fn: Listener | null): void {
		if (fn === null) {
			captureCallback = null;
			return;
		}
		if (typeof fn !== "function") throw invalidArgType("fn", ["function", "null"], fn);
		if (captureCallback !== null) {
			throw codedError(
				"ERR_UNCAUGHT_EXCEPTION_CAPTURE_ALREADY_SET",
				"`process.setupUncaughtExceptionCapture()` was called while a capture callback was already active",
			);
		}
		captureCallback = fn;
		loop.setUncaughtHandler(onUncaughtException);
	}

	/** Source maps are not applied to stack traces: a no-op. */
	setSourceMapsEnabled(_enabled: boolean): void {}

	/** Calls `maybeRefable.ref()` when it has one. */
	ref(maybeRefable: Dynamic): void {
		if (typeof maybeRefable?.ref === "function") maybeRefable.ref();
	}

	/** Calls `maybeRefable.unref()` when it has one. */
	unref(maybeRefable: Dynamic): void {
		if (typeof maybeRefable?.unref === "function") maybeRefable.unref();
	}

	/**
	 * Loads the dotenv file `path` (default `.env`; a string, as Bun requires) into
	 * `process.env`, parsed as `util.parseEnv` does; keys already set keep their values.
	 */
	loadEnvFile(path?: string): void {
		const file = path === undefined ? ".env" : path;
		validateString(file, "path");
		let content: string;
		try {
			const handle = builtins.open(file, "rb");
			try {
				content = handle.read().decode("utf-8", "replace");
			} finally {
				handle.close();
			}
		} catch (e) {
			return uvException(e, "open", file);
		}
		const parsed = natives.builtin("node:util").parseEnv(content);
		const env = this.env;
		for (const key in parsed) {
			if (!Object.hasOwn(env, key)) env[key] = parsed[key];
		}
	}

	/** `process.stdin`, resumed. */
	openStdin(): Input {
		const input = this.stdin;
		input.resume();
		return input;
	}

	kill(pid: number, signal: number | string = "SIGTERM"): boolean {
		const number = typeof signal === "number" ? signal : builtins.__import__("signal")[signal];
		posix.kill(pid, number);
		return true;
	}

	/**
	 * Node's `emitWarning(warning, type, code, ctor)`: a warning object from a string, or an
	 * `Error`, emitted as `warning` on the next tick. A `DeprecationWarning` is dropped under
	 * `noDeprecation` and thrown on the next tick under `throwDeprecation`.
	 */
	emitWarning(warning: Dynamic, type?: Dynamic, code?: Dynamic, ctor?: Dynamic): void {
		// Node's fast path, ahead of any validation.
		if ((process as Dynamic).noDeprecation && type === "DeprecationWarning") return;
		let detail: Dynamic;
		if (type !== null && typeof type === "object" && !Array.isArray(type)) {
			ctor = type.ctor;
			code = type.code;
			if (typeof type.detail === "string") detail = type.detail;
			type = type.type || "Warning";
		} else if (typeof type === "function") {
			ctor = type;
			code = undefined;
			type = "Warning";
		}
		if (type !== undefined) validateString(type, "type");
		if (typeof code === "function") {
			ctor = code;
			code = undefined;
		} else if (code !== undefined) {
			validateString(code, "code");
		}
		if (typeof warning === "string") {
			warning = createWarningObject(warning, type, code, ctor, detail);
		} else if (!(warning instanceof Error)) {
			throw invalidArgType("warning", ["Error", "string"], warning);
		}
		const options: Dynamic = process;
		if (warning.name === "DeprecationWarning") {
			if (options.noDeprecation) return;
			if (options.throwDeprecation) {
				// Thrown a tick later, so that the warnings before it are printed first.
				process.nextTick(() => {
					throw warning;
				});
				return;
			}
		}
		process.nextTick(() => {
			process.emit("warning", warning);
		});
	}

	addListener(type: Dynamic, listener: Listener): this {
		super.addListener(type, listener);
		installHook(type);
		return this;
	}

	on(type: Dynamic, listener: Listener): this {
		super.on(type, listener);
		installHook(type);
		return this;
	}

	removeListener(type: Dynamic, listener: Listener): this {
		super.removeListener(type, listener);
		if (typeof type === "string" && signalHandlers.has(type)) unsubscribeSignal(type);
		return this;
	}

	removeAllListeners(...types: (string | symbol)[]): this {
		super.removeAllListeners(...types);
		if (types.length === 0) {
			for (const event of signalHandlers.keys()) unsubscribeSignal(event);
		} else if (typeof types[0] === "string") unsubscribeSignal(types[0]);
		return this;
	}

	prependListener(type: Dynamic, listener: Listener): this {
		super.prependListener(type, listener);
		installHook(type);
		return this;
	}
}

const process = new Process();

/**
 * The IPC channel of a child started with one (`Bun.spawn({ ipc })`, `child_process.fork`):
 * `NODE_CHANNEL_FD` names the socket and `NODE_CHANNEL_SERIALIZATION_MODE` its format; both
 * leave the environment. `process.send`, `disconnect` and `channel` are set, `connected`
 * turns true, and `message`/`disconnect` events arrive; the channel keeps the program alive
 * while it has a `message` or `disconnect` listener.
 */
function setupChannel(): void {
	const channelKey = builtins.bytes("NODE_CHANNEL_FD", "ascii");
	if (!operator.contains(posix.environ, channelKey)) return;
	const fd = Number.parseInt(envText(operator.getitem(posix.environ, channelKey)), 10);
	const env = process.env;
	const mode = env.NODE_CHANNEL_SERIALIZATION_MODE === "json" ? "json" : "advanced";
	for (const name of ["NODE_CHANNEL_FD", "NODE_CHANNEL_SERIALIZATION_MODE"]) {
		delete env[name];
		const key = builtins.bytes(name, "ascii");
		if (operator.contains(posix.environ, key)) operator.delitem(posix.environ, key);
		posix.unsetenv(name);
	}
	if (!(fd >= 0)) return;
	const { channelFromFd, channelClosed, sendArguments, validateMessage } = natives.builtin("internal:bun/ipc");
	ipcConnected = true;
	const channel = channelFromFd(fd, mode, {
		message: (message: unknown, internal: boolean) => {
			if (!internal) process.emit("message", message, undefined);
		},
		close: () => {
			ipcConnected = false;
			loop.nextTick(() => process.emit("disconnect"));
		},
	});
	const syncRef = () => {
		if (process.listenerCount("message") + process.listenerCount("disconnect") > 0) channel.ref();
		else channel.unref();
	};
	syncRef();
	process.on("newListener", (type: unknown) => {
		if (type === "message" || type === "disconnect") loop.nextTick(syncRef);
	});
	process.on("removeListener", (type: unknown) => {
		if (type === "message" || type === "disconnect") syncRef();
	});
	process.send = function send(...args: Dynamic[]): boolean {
		const [message, internal, callback]: [unknown, boolean, Dynamic] = sendArguments(args);
		if (!channel.connected) {
			const error = channelClosed("Channel closed");
			if (callback !== null) loop.nextTick(callback, error);
			else loop.nextTick(() => process.emit("error", error));
			return false;
		}
		validateMessage(message);
		return channel.send(message, internal, callback);
	};
	process.disconnect = function disconnect(): void {
		if (!channel.connected) {
			const error = codedError("ERR_IPC_DISCONNECTED", "IPC channel is already disconnected", Error);
			loop.nextTick(() => process.emit("error", error));
			return;
		}
		channel.disconnect();
	};
	process.channel = {
		fd,
		ref: () => channel.ref(),
		unref: () => channel.unref(),
		hasRef: () => channel.hasRef(),
	};
}
setupChannel();

export default process;
