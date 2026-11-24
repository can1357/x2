// node:process — the `process` object: argv and the environment, exit and exit codes, the
// stdio streams, timing and resource usage, and the process events, over Python's `sys`,
// `posix`, `time` and `resource` and the JS host (`internal:loop`).
//
// `process.argv` follows `sys.argv` (`[execPath, absolute script path, ...arguments]`),
// rebuilt when `sys.argv` is replaced. `process.exit()` emits `exit` and raises
// `SystemExit`, which JS code cannot catch; a program that runs to its end emits `exit`
// through the host's `onExit` hook. `exit`, `beforeExit`, `uncaughtException` and
// `unhandledRejection` listeners install their host hook when added. `process.env` is a
// snapshot of the environment taken on first use; writes of `TZ` also set the process time
// zone, as Bun's do (JSEnvironmentVariableMap.cpp). x2 has no separate JS heap:
// `memoryUsage()` reports the resident set size for the heap figures.

import * as builtins from "py:builtins";
import * as operator from "py:_operator";
import * as posix from "py:posix";
import * as sys from "py:sys";
import * as time from "py:time";
import * as icu from "internal:icu";
import * as loop from "internal:loop";
import { mockClock, mockedHrtime, mockedHrtimeBigint, mockedPerformanceNow } from "internal:mock-clock";
import { Buffer } from "node:buffer";
import { EventEmitter } from "node:events";
import { codedError, invalidArgType, uvException } from "internal:errors";
import * as natives from "internal:modules";
import { validateInteger } from "internal:validators";
import { dlopen } from "internal:napi";
import type { stdin } from "internal:stdin";

/** A JS or Python value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;
type Listener = (...args: Dynamic[]) => unknown;

/** `path` made absolute against the working directory and normalized, like `path.resolve`. */
function resolvePath(path: string): string {
	if (path.startsWith("/") && !path.includes("/.") && !path.includes("//") && (path.length === 1 || !path.endsWith("/"))) {
		return path;
	}
	const parts: string[] = [];
	for (const part of (path.startsWith("/") ? path : `${posix.getcwd()}/${path}`).split("/")) {
		if (part === "" || part === ".") continue;
		if (part === "..") parts.pop();
		else parts.push(part);
	}
	return `/${parts.join("/")}`;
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

/** Writes the bytes of `view` to the Python text stream `stream`, after its pending text. */
function writeBytes(stream: Dynamic, view: Dynamic): void {
	const data = builtins.bytes(new Uint8Array(view.buffer, view.byteOffset, view.byteLength));
	const binary = builtins.getattr(stream, "buffer", null);
	if (binary === null) {
		stream.write(data.decode("utf-8", "replace"));
		return;
	}
	stream.flush();
	binary.write(data);
}

/**
 * `process.stdout` / `process.stderr`: writes go to Python's `sys.stdout` / `sys.stderr`
 * and complete before `write` returns, so the `Writable` state shows nothing buffered
 * (`writableLength` 0, never `writableNeedDrain`) and `end()` finishes at once.
 */
class WriteStream extends EventEmitter {
	fd: number;
	isTTY: boolean | undefined;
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
		if (posix.isatty(fd)) {
			this.isTTY = true;
			let columns = this.columns;
			let rows = this.rows;
			const resize = () => {
				if (this.columns === columns && this.rows === rows) return;
				columns = this.columns;
				rows = this.rows;
				this.emit("resize");
			};
			this.on("newListener", (event: unknown) => {
				if (event === "resize" && this.listenerCount(event) === 0) process.on("SIGWINCH", resize);
			});
			this.on("removeListener", (event: unknown) => {
				if (event === "resize" && this.listenerCount(event) === 0) process.removeListener("SIGWINCH", resize);
			});
		}
	}

	/** Writes a string (in `encoding`, default UTF-8) or the bytes of a Buffer or typed array. */
	write(chunk: Dynamic, encoding?: Dynamic, callback?: Listener): boolean {
		if (typeof encoding === "function") {
			callback = encoding;
			encoding = undefined;
		}
		const stream = sys[this._name];
		if (typeof chunk === "string") {
			if (encoding === undefined || encoding === null || encoding === "utf8" || encoding === "utf-8") stream.write(chunk);
			else writeBytes(stream, Buffer.from(chunk, encoding));
		} else if (ArrayBuffer.isView(chunk)) {
			writeBytes(stream, chunk);
		} else {
			throw invalidArgType("chunk", ["string", "Buffer", "TypedArray", "DataView"], chunk);
		}
		if (this.isTTY) stream.flush();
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

	get columns(): number | undefined {
		return this.isTTY ? posix.get_terminal_size(this.fd).columns : undefined;
	}

	get rows(): number | undefined {
		return this.isTTY ? posix.get_terminal_size(this.fd).lines : undefined;
	}
}

/** `process.hrtime([previous])`: `[seconds, nanoseconds]` of a monotonic clock (the fake
 * timers' clock while `bun:test` fakes it). */
function hrtime(previous?: [number, number]): [number, number] {
	const [seconds, nanos] = mockClock.active ? mockedHrtime() : builtins.divmod(time.monotonic_ns(), 1000000000);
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
	return mockClock.active ? mockedHrtimeBigint() : BigInt(time.monotonic_ns());
};

let resourceModule: Dynamic;

function rusage(): Dynamic {
	if (resourceModule === undefined) resourceModule = builtins.__import__("resource");
	return resourceModule.getrusage(resourceModule.RUSAGE_SELF);
}

/** The resident set size in bytes: `/proc/self/statm` on Linux, else the peak RSS. */
function residentSetSize(): number {
	if (sys.platform.startsWith("linux")) {
		try {
			const statm = builtins.open("/proc/self/statm", "r");
			try {
				return Number(statm.read().split(" ")[1]) * posix.sysconf("SC_PAGE_SIZE");
			} finally {
				statm.close();
			}
		} catch {
			// Fall back to the peak below.
		}
	}
	const peak = rusage().ru_maxrss;
	return sys.platform === "darwin" ? peak : peak * 1024;
}

function platformName(): string {
	const name: string = sys.platform;
	if (name.startsWith("linux")) return "linux";
	if (name.startsWith("freebsd")) return "freebsd";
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
let stdinCache: typeof stdin | undefined;
let envCache: Dynamic;
let configCache: Dynamic;
let featuresCache: Dynamic;
/** `process.versions`, built on first use. */
let versionsCache: Dynamic;
let exitCode: Dynamic;
let exiting = false;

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

function onUncaughtException(err: unknown): void {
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
	stdout: WriteStream;
	stderr: WriteStream;
	nextTick: (callback: Listener, ...args: Dynamic[]) => void;
	hrtime: Dynamic;
	declare mainModule: Dynamic;

	constructor() {
		super();
		this.platform = platformName();
		this.arch = archName();
		this.pid = posix.getpid();
		this.execPath = sys.executable;
		this.execArgv = [];
		this.stdout = new WriteStream(1, "stdout");
		this.stderr = new WriteStream(2, "stderr");
		this.nextTick = loop.nextTick;
		this.hrtime = hrtime;
		// CommonJS entry metadata is an own property, but the module need not exist yet.
		Object.defineProperty(this, "mainModule", {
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
	}

	/** The input stream is opened lazily, after process and the stream library are initialized. */
	get stdin(): typeof stdin {
		return stdinCache ??= natives.builtin("internal:stdin").stdin;
	}

	/** `[execPath, absolute script path, ...arguments]`, following `sys.argv`. */
	get argv(): string[] {
		const source = sys.argv;
		if (argvCache === undefined || argvSource !== source) {
			argvSource = source;
			const length: number = source.length;
			const script: string = length > 0 ? source[0] : "";
			const out = [this.execPath];
			if (script !== "" && script !== "-c" && script !== "-m" && script !== "-") out.push(resolvePath(script));
			for (let i = 1; i < length; i++) out.push(source[i]);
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
		if (envCache === undefined) {
			const snapshot: Dynamic = {};
			const environ = posix.environ;
			for (const key of builtins.list(environ)) {
				snapshot[envText(key)] = envText(operator.getitem(environ, key));
			}
			envCache = new Proxy(snapshot, envHandler);
		}
		return envCache;
	}

	set env(value: Dynamic) {
		envCache = value;
	}

	/** Component versions, as Bun reports them (built on first use). */
	get versions(): Dynamic {
		if (versionsCache === undefined) {
			const [icuVersion, unicodeVersion]: string[] = icu.versions();
			versionsCache = { icu: icuVersion, unicode: unicodeVersion };
		}
		return versionsCache;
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

	/** Emits `exit` and ends the program with `code` (default `process.exitCode`, else 0). */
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
		return sys.exit(exitStatus(exitCode));
	}

	abort(): never {
		return posix.abort();
	}

	cwd(): string {
		return posix.getcwd();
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
		dlopen(...args);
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
		return (mockClock.active ? mockedPerformanceNow() : loop.now()) / 1000;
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
		const rss = residentSetSize();
		return { rss, heapTotal: rss, heapUsed: rss, external: 0, arrayBuffers: 0 };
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

	kill(pid: number, signal: number | string = "SIGTERM"): boolean {
		const number = typeof signal === "number" ? signal : builtins.__import__("signal")[signal];
		posix.kill(pid, number);
		return true;
	}

	/** Emits `warning` on the next tick, as Node does, and prints `(x2:PID) Name: message` on stderr. */
	emitWarning(warning: Dynamic, type?: Dynamic, code?: string): void {
		let w = warning;
		if (typeof warning === "string") {
			w = new Error(warning);
			w.name = typeof type === "string" ? type : typeof type === "object" && type?.type ? type.type : "Warning";
			if (code !== undefined) w.code = code;
		}
		this.nextTick(() => {
			this.emit("warning", w);
			sys.stderr.write(`(x2:${this.pid}) ${w.code !== undefined ? `[${w.code}] ` : ""}${w.name}: ${w.message}\n`);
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
 * leave the environment. `process.send`, `connected`, `disconnect` and `channel` appear, and
 * `message`/`disconnect` events arrive; the channel keeps the program alive while it has a
 * `message` or `disconnect` listener.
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
	const target = process as Dynamic;
	target.connected = true;
	const channel = channelFromFd(fd, mode, {
		message: (message: unknown, internal: boolean) => {
			if (!internal) process.emit("message", message, undefined);
		},
		close: () => {
			target.connected = false;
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
	target.send = function send(...args: Dynamic[]): boolean {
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
	target.disconnect = function disconnect(): void {
		if (!channel.connected) {
			const error = codedError("ERR_IPC_DISCONNECTED", "IPC channel is already disconnected", Error);
			loop.nextTick(() => process.emit("error", error));
			return;
		}
		channel.disconnect();
	};
	target.channel = {
		fd,
		ref: () => channel.ref(),
		unref: () => channel.unref(),
		hasRef: () => channel.hasRef(),
	};
}
setupChannel();

export default process;
