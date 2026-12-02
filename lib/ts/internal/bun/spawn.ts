// internal:bun/spawn — `Bun.spawn`, `Bun.spawnSync`, `Subprocess` and `SyncSubprocess`
// (src/runtime/api/bun/js_bun_spawn_bindings.rs, subprocess.rs and spawn/stdio.rs at
// bun-v1.4.4).
//
// Options are read in Bun's order with Bun's messages. The child starts through
// `internal:spawn`'s `uv_spawn` (the executable is looked up first, as libuv's execvp does, so
// a missing one throws `Executable not found in $PATH`). Its exit and its pipes are libuv
// handles (ADR 0202): the exit arrives through `uv_exit_cb`, stdout and stderr are read through
// `uv_read_start` into buffers or `ReadableStream`s, and stdin is a `FileSink` (or fed from a
// Blob, buffer or `ReadableStream`). `spawnSync` waits in `internal:spawn`'s `runSync`, which
// runs the child on a private libuv loop and no JS at all: no timer, I/O or IPC callback of the
// program can fire before it returns.

import * as io from "internal:spawn";
import * as loop from "internal:loop";
import * as builtins from "py:builtins";
import * as operator from "py:_operator";
import * as errno from "py:errno";
import * as posix from "py:posix";
import * as sys from "py:sys";
import { Buffer } from "node:buffer";
import { constants as osConstants } from "node:os";
import { codedError } from "internal:errors";
import { AbortSignal } from "internal:event-target";
import * as natives from "internal:modules";
import { invalidArguments, invalidArgValue, invalidArgumentTypeValue, outOfRange, systemError } from "internal:bun/errors";
import { FileSink, kProcessExited } from "internal:bun/file-sink";
import { IpcChannel, channelClosed, sendArguments, validateMessage, type Mode } from "internal:bun/ipc";
import { Terminal, kChildExited, kInlineSpawned, kMarkInlineSpawned, kSlaveFd } from "internal:bun/terminal";
import { which } from "internal:bun/which";
import { lazyModule } from "internal:pyutil";
import { MapPrototypeHas, MapPrototypeSet, SymbolFor } from "internal:primordials";

// Python's `os` (for `fsencode`/`fsdecode`) loads with the first environment read.
const pyos: () => Dynamic = lazyModule("os");

/** A JS or Python value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;
type Callback = (...args: Dynamic[]) => unknown;

const CHUNK = 65536;
/** `spawn`'s mark on the errno of a failure to enter the cgroup. */
const CGROUP_FAILURE = 0x10000;
/** libuv's `_PATH_DEFPATH`, used when `PATH` is empty (`BUN_DEFAULT_PATH_FOR_SPAWN`). */
const DEFAULT_PATH = "/usr/bin:/bin";
const O_RDONLY = 0;
const O_WRONLY = 1;
const O_CREAT = sys.platform === "darwin" ? 0x200 : 0o100;
const O_TRUNC = sys.platform === "darwin" ? 0x400 : 0o1000;
const O_DIRECTORY = sys.platform === "darwin" ? 0x100000 : 0o200000;

/** The names of Bun's `SignalCode` enum, in its order (its `to_enum` message). */
const SIGNAL_NAMES = [
	"SIGHUP", "SIGINT", "SIGQUIT", "SIGILL", "SIGTRAP", "SIGABRT", "SIGBUS", "SIGFPE", "SIGKILL", "SIGUSR1",
	"SIGSEGV", "SIGUSR2", "SIGPIPE", "SIGALRM", "SIGTERM", "SIGCHLD", "SIGCONT", "SIGSTOP", "SIGTSTP", "SIGTTIN",
	"SIGTTOU", "SIGURG", "SIGXCPU", "SIGXFSZ", "SIGVTALRM", "SIGPROF", "SIGWINCH", "SIGIO", "SIGSYS",
];
const platformSignals: { [name: string]: number } = osConstants.signals;
/** Platform signal number → Bun's name for it. */
const signalNameOf = new Map<number, string>();
for (let i = 0; i < SIGNAL_NAMES.length; i++) {
	const name = SIGNAL_NAMES[i];
	const number = platformSignals[name];
	if (number !== undefined && !MapPrototypeHas(signalNameOf, number)) MapPrototypeSet(signalNameOf, number, name);
}
const SIGTERM = platformSignals.SIGTERM;

/** `SignalCode.fromJS`: a platform signal number (`SIGTERM` for none). */
export function signalFromJS(value: unknown): number {
	if (typeof value === "number") {
		if (Number.isNaN(value)) return SIGTERM;
		if (!Number.isFinite(value) || Math.trunc(value) !== value) throw invalidArguments("Unknown signal");
		if (value < 0) throw invalidArguments("Invalid signal: must be >= 0");
		if (value > 31) throw invalidArguments("Invalid signal: must be < 32");
		return value;
	}
	if (typeof value === "string") {
		if (value.length === 0) return SIGTERM;
		if (!SIGNAL_NAMES.includes(value)) {
			throw invalidArguments(`signal must be one of ${SIGNAL_NAMES.slice(0, -1).map(name => `'${name}'`).join(", ")} or '${SIGNAL_NAMES[SIGNAL_NAMES.length - 1]}'`);
		}
		return platformSignals[value];
	}
	if (value !== undefined && value !== null) throw invalidArguments("Invalid signal: must be a string or an integer");
	return SIGTERM;
}

/** `signalCode`'s value: Bun's name of the signal, else its number. */
function signalValue(signal: number): string | number {
	return signalNameOf.get(signal) ?? signal;
}

/** `bun_fmt::quote`: a JSON string literal. */
function quote(text: string): string {
	return JSON.stringify(text);
}

/** `validate_integer_range` of an option. */
function integerOption(value: unknown, name: string, min: number, max: number): number {
	if (typeof value !== "number") {
		throw invalidArguments(`The "${name}" property must be of type number. Received ${value === null ? "null" : typeof value}`);
	}
	if (!Number.isInteger(value)) throw invalidArguments(`The "${name}" property must be of type integer. Received number`);
	if (value < min || value > max) throw outOfRange(name, `>= ${min} and <= ${max}`, value);
	return value;
}

/** A JSC "truthy" option (`get_truthy`). */
function truthy(options: Dynamic, name: string): Dynamic {
	const value = options[name];
	return value ? value : undefined;
}

/** Python's buffered `sys.stdout`/`sys.stderr` go out before the child writes to the same descriptors. */
function flushPythonStdio(): void {
	for (const stream of [sys.stdout, sys.stderr]) if (stream !== null) stream.flush();
}

// ---------------------------------------------------------------------------------------
// Stdio.
// ---------------------------------------------------------------------------------------

type Stdio =
	| { kind: "inherit" }
	| { kind: "ignore" }
	| { kind: "pipe" }
	| { kind: "socket-fd" }
	| { kind: "ipc" }
	| { kind: "fd"; fd: number }
	| { kind: "path"; path: string }
	| { kind: "bytes"; bytes: Uint8Array }
	| { kind: "stream"; stream: Dynamic };

const NAMES = ["stdin", "stdout", "stderr"];

/** A `Blob`'s file reference (`Bun.file`): `{ fd }` or `{ path }`, `null` for an in-memory blob. */
export const kFileReference = SymbolFor("x2.bun.file.reference");

/**
 * The bytes of a Blob, or of a Response/Request body that is not a stream, without using it
 * (`internal:fetch/body`, loaded the first time a web body is given as stdio).
 */
function syncBytesOf(value: unknown): Uint8Array | undefined {
	return natives.builtin("internal:fetch/body").syncBytesOf(value);
}

/** Bun's (and Node's) `ReadableStream` [[disturbed]] getter. */
const kDisturbed = SymbolFor("nodejs.stream.disturbed");

function isReadableStream(value: unknown): boolean {
	return typeof ReadableStream === "function" && value instanceof ReadableStream;
}

/** `Stdio::extract_blob`. */
function extractBlob(blob: Dynamic, i: number): Stdio {
	const file = blob[kFileReference];
	if (file !== undefined && file !== null) {
		if (typeof file.fd === "number") return file.fd === i ? { kind: "inherit" } : { kind: "fd", fd: file.fd };
		return { kind: "path", path: String(file.path) };
	}
	if (i === 1 || i === 2) throw invalidArguments("Blobs are immutable, and cannot be used for stdout/stderr");
	if (blob.size === 0) return { kind: "ignore" };
	if (i !== 0) throw invalidArguments(`Blob cannot be used for stdio[${i}] yet`);
	const bytes = syncBytesOf(blob);
	if (bytes === undefined) throw invalidArguments(`Blob cannot be used for stdio[${i}] yet`);
	return { kind: "bytes", bytes };
}

/** `Stdio::extract`: `undefined` keeps the default. */
function extractStdio(value: unknown, i: number, sync: boolean): Stdio | undefined {
	if (value === undefined) return undefined;
	if (value === null) return { kind: "ignore" };
	if (typeof value === "string") {
		switch (value) {
			case "inherit":
				return { kind: "inherit" };
			case "ignore":
				return { kind: "ignore" };
			case "pipe":
			case "overlapped":
				return { kind: "pipe" };
			case "socket-fd":
				if (i < 3) throw invalidArguments("stdio: 'socket-fd' is only supported at indices >= 3");
				if (sync) throw invalidArguments("stdio: 'socket-fd' cannot be used with spawnSync");
				return { kind: "socket-fd" };
			case "ipc":
				return { kind: "ipc" };
		}
		throw invalidArguments("stdio must be an array of 'inherit', 'pipe', 'ignore', Bun.file(pathOrFd), number, or null");
	}
	if (typeof value === "number") {
		const fd = value | 0;
		if (fd < 0) throw invalidArguments("file descriptor must be a positive integer");
		if (fd >= 2147483647) throw invalidArguments(`file descriptor must be a valid integer, received: ${value}`);
		if (fd === 0) {
			if (i === 1 || i === 2) throw invalidArguments("stdin cannot be used for stdout or stderr");
			return { kind: "inherit" };
		}
		if (fd === 1 || fd === 2) {
			if (i === 0) throw invalidArguments("stdout and stderr cannot be used for stdin");
			if (fd === i) return { kind: "inherit" };
		}
		return { kind: "fd", fd };
	}
	const object = value as Dynamic;
	if (typeof Blob === "function" && object instanceof Blob) return extractBlob(object, i);
	if ((typeof Response === "function" && object instanceof Response) || (typeof Request === "function" && object instanceof Request)) {
		return extractBody(object, i, sync);
	}
	if (isReadableStream(object)) return extractStream(object, i, sync);
	if (object instanceof ArrayBuffer || ArrayBuffer.isView(object) || (typeof SharedArrayBuffer === "function" && object instanceof SharedArrayBuffer)) {
		const bytes = ArrayBuffer.isView(object)
			? new Uint8Array(object.buffer, object.byteOffset, object.byteLength)
			: new Uint8Array(object as ArrayBuffer);
		if (bytes.length === 0) return { kind: "ignore" };
		if (i === 1 || i === 2) throw invalidArguments("ArrayBufferView cannot be used for stdout/stderr yet");
		// Past stdin Bun opens a socket pair as for "pipe" and never writes the bytes.
		if (i > 2) return { kind: "pipe" };
		return { kind: "bytes", bytes: bytes.slice() };
	}
	throw invalidArguments("stdio must be an array of 'inherit', 'ignore', or null");
}

/** A `ReadableStream` given as stdio (`Stdio::extract`'s stream arm). */
function extractStream(stream: Dynamic, i: number, sync: boolean): Stdio {
	if (i > 2) throw invalidArguments(`ReadableStream cannot be used for stdio[${i}] yet`);
	const name = NAMES[i];
	if (sync) throw invalidArguments(`'${name}' ReadableStream cannot be used in sync mode`);
	if (stream[kDisturbed] === true || stream.locked) throw codedError("ERR_INVALID_STATE", `'${name}' ReadableStream has already been used`, TypeError);
	return { kind: "stream", stream };
}

/** A `Response`/`Request` given as stdio (`extract_body_value`). */
function extractBody(owner: Dynamic, i: number, sync: boolean): Stdio {
	if (owner.bodyUsed) throw codedError("ERR_BODY_ALREADY_USED", "Body already used", TypeError);
	const bytes = syncBytesOf(owner);
	if (bytes !== undefined) {
		if (i === 1 || i === 2) throw invalidArguments("Blobs are immutable, and cannot be used for stdout/stderr");
		if (bytes.length === 0) return { kind: "ignore" };
		if (i !== 0) throw invalidArguments(`Blob cannot be used for stdio[${i}] yet`);
		return { kind: "bytes", bytes };
	}
	const body = owner.body;
	if (body === null || body === undefined) return { kind: "ignore" };
	if (sync) throw invalidArguments("ReadableStream cannot be used in sync mode");
	if (i === 1) throw invalidArguments("ReadableStream cannot be used for stdout yet. For now, do .stdout");
	if (i === 2) throw invalidArguments("ReadableStream cannot be used for stderr yet. For now, do .stderr");
	if (i > 2) throw invalidArguments(`ReadableStream cannot be used for stdio[${i}] yet`);
	if (body.locked) throw codedError("ERR_BODY_ALREADY_USED", "ReadableStream has already been used", TypeError);
	return { kind: "stream", stream: body };
}

function isPiped(stdio: Stdio): boolean {
	return stdio.kind === "pipe" || stdio.kind === "bytes" || stdio.kind === "stream";
}

// ---------------------------------------------------------------------------------------
// Options.
// ---------------------------------------------------------------------------------------

interface Spawn {
	sync: boolean;
	argv: string[];
	file: string;
	cwd: string | undefined;
	env: string[];
	stdio: Stdio[];
	extra: Stdio[];
	detached: boolean;
	lazy: boolean;
	uid: number | undefined;
	gid: number | undefined;
	timeout: number | undefined;
	killSignal: number;
	maxBuffer: number | undefined;
	onExit: Callback | null;
	onDisconnect: Callback | null;
	ipc: Callback | null;
	serialization: Mode;
	signal: AbortSignal | null;
	terminal: Terminal | null;
	terminalInline: boolean;
	/** Linux's `cgroup` option: a directory path or descriptor the child starts inside. */
	cgroup: { path: string } | { fd: number } | undefined;
}

/** A variable of the environment the program started with (Bun's env loader), or "". */
export function startupEnv(name: string): string {
	const key = pyos().fsencode(name);
	return operator.contains(posix.environ, key) ? pyos().fsdecode(operator.getitem(posix.environ, key)) : "";
}

/**
 * The environment a child inherits: the one the program started with, as `K=V` lines. As in
 * Bun, later changes to `process.env` do not reach children unless passed as `env`.
 */
function inheritedEnv(): string[] {
	const environ = posix.environ;
	const lines: string[] = [];
	for (const key of builtins.list(environ)) {
		lines.push(`${pyos().fsdecode(key)}=${pyos().fsdecode(operator.getitem(environ, key))}`);
	}
	return lines;
}

/** `get_argv`: resolves the executable and checks every argument. */
function readArgv(cmd: unknown, path: string, cwd: string, argv0: string | undefined): [string, string[]] {
	if (cmd === undefined || cmd === null) throw invalidArguments("cmd must be an array of strings");
	const items: unknown[] = typeof cmd === "object" || typeof cmd === "string" ? Array.from(cmd as ArrayLike<unknown>) : [];
	if (items.length === 0) throw invalidArguments("cmd must not be empty");
	const arg0 = String(items[0]);
	if (arg0.includes("\u0000")) throw invalidArgValue(`The argument 'args[0]' must be a string without null bytes. Received ${quote(arg0)}`);
	let file = arg0;
	if (!arg0.includes("/")) {
		const found = which(path.length > 0 ? path : DEFAULT_PATH, cwd, arg0);
		if (found === null) {
			const err: Dynamic = new Error(`Executable not found in $PATH: "${arg0}"`);
			err.code = "ENOENT";
			err.path = arg0;
			err.errno = -errno.ENOENT;
			throw err;
		}
		file = found;
	}
	const argv = [argv0 ?? arg0];
	for (let i = 1; i < items.length; i++) {
		const arg = String(items[i]);
		if (arg.includes("\u0000")) throw invalidArgValue(`The argument 'args[${i}]' must be a string without null bytes. Received "${arg}"`);
		argv.push(arg);
	}
	return [file, argv];
}

/** `spawn_maybe_sync`'s option reading. */
function readOptions(sync: boolean, first: unknown, second: unknown): Spawn {
	let cmd: unknown;
	let options: Dynamic;
	if (first === undefined || first === null) throw invalidArguments("cmd must be an array");
	if (Array.isArray(first)) {
		cmd = first;
		options = second;
	} else if (typeof first !== "object" && typeof first !== "function") {
		throw invalidArguments("cmd must be an array");
	} else if (truthy(first, "cmd") !== undefined) {
		cmd = (first as Dynamic).cmd;
		options = first;
	} else throw invalidArguments("cmd must be an array");

	const spec: Spawn = {
		sync,
		argv: [],
		file: "",
		cwd: undefined,
		env: [],
		stdio: sync ? [{ kind: "ignore" }, { kind: "pipe" }, { kind: "pipe" }] : [{ kind: "ignore" }, { kind: "pipe" }, { kind: "inherit" }],
		extra: [],
		detached: false,
		lazy: false,
		uid: undefined,
		gid: undefined,
		timeout: undefined,
		killSignal: SIGTERM,
		maxBuffer: undefined,
		onExit: null,
		onDisconnect: null,
		ipc: null,
		serialization: "advanced",
		signal: null,
		terminal: null,
		terminalInline: false,
		cgroup: undefined,
	};
	let path = startupEnv("PATH");
	let cwd: string = process.cwd();
	let argv0: string | undefined;
	let overrideEnv = false;
	const isObject = options !== null && (typeof options === "object" || typeof options === "function");
	if (!isObject) {
		[spec.file, spec.argv] = readArgv(cmd, path, cwd, argv0);
		spec.env = inheritedEnv();
		return spec;
	}
	const argv0Value = truthy(options, "argv0");
	if (argv0Value !== undefined) {
		const text = String(argv0Value);
		if (text.length > 0) {
			if (text.includes("\u0000")) throw invalidArgValue(`The property 'options.argv0' must be a string without null bytes. Received ${quote(text)}`);
			argv0 = text;
		}
	}
	const cwdValue = truthy(options, "cwd");
	if (cwdValue !== undefined) {
		const text = String(cwdValue);
		if (text.length > 0) {
			if (text.includes("\u0000")) throw invalidArgValue(`The property 'options.cwd' must be a string without null bytes. Received ${quote(text)}`);
			cwd = text;
			spec.cwd = text;
		}
	}
	if (sync && truthy(options, "terminal") !== undefined) {
		throw invalidArguments("terminal option is only supported for Bun.spawn, not Bun.spawnSync");
	}
	if (!sync) {
		const ipc = truthy(options, "ipc");
		if (typeof ipc === "function") {
			const mode = truthy(options, "serialization");
			if (mode !== undefined) {
				if (typeof mode !== "string") throw invalidArguments("Expected serialization to be a string for 'spawn'.");
				if (mode !== "json" && mode !== "advanced") throw invalidArguments('serialization must be "json" or "advanced"');
				spec.serialization = mode;
			}
			spec.ipc = ipc;
		}
	}
	const signal = truthy(options, "signal");
	if (signal !== undefined) {
		if (!(signal instanceof AbortSignal)) throw invalidArgumentTypeValue("signal", "AbortSignal", signal);
		if (signal.aborted) {
			const error: Dynamic = new Error("The operation was aborted", { cause: signal.reason });
			error.name = "AbortError";
			error.code = "ABORT_ERR";
			throw error;
		}
		spec.signal = signal;
	}
	const onDisconnect = truthy(options, "onDisconnect");
	if (onDisconnect !== undefined) {
		if (typeof onDisconnect !== "function") throw invalidArguments("onDisconnect must be a function or undefined");
		spec.onDisconnect = onDisconnect;
	}
	const onExit = truthy(options, "onExit");
	if (onExit !== undefined) {
		if (typeof onExit !== "function") throw invalidArguments("onExit must be a function or undefined");
		spec.onExit = onExit;
	}
	const envValue = truthy(options, "env");
	if (envValue !== undefined) {
		if (typeof envValue !== "object" && typeof envValue !== "function") throw invalidArguments("env must be an object");
		overrideEnv = true;
		path = "";
		for (const key in envValue) {
			if (!Object.hasOwn(envValue, key)) continue;
			const raw = envValue[key];
			if (raw === undefined) continue;
			const text = String(raw);
			if (key.includes("\u0000")) throw invalidArgValue(`The property 'options.env['${key}']' must be a string without null bytes. Received "${key}"`);
			if (text.includes("\u0000")) throw invalidArgValue(`The property 'options.env['${key}']' must be a string without null bytes. Received "${text}"`);
			spec.env.push(`${key}=${text}`);
			if (key === "PATH") path = text;
		}
	}
	[spec.file, spec.argv] = readArgv(cmd, path, cwd, argv0);

	const stdio = options.stdio;
	if (stdio === null) {
		// A null `stdio` keeps every default and hides `stdin`/`stdout`/`stderr`, as in Bun.
	} else if (stdio !== undefined) {
		if (!Array.isArray(stdio)) throw invalidArguments("stdio must be an array");
		for (let i = 0; i < stdio.length; i++) {
			const extracted = extractStdio(stdio[i], i, sync);
			if (i < 3) {
				if (extracted !== undefined) spec.stdio[i] = extracted;
			} else spec.extra.push(extracted ?? { kind: "ignore" });
		}
	} else {
		for (const [i, name] of [[0, "stdin"], [2, "stderr"], [1, "stdout"]] as const) {
			const extracted = extractStdio(options[name], i, sync);
			if (extracted !== undefined) spec.stdio[i] = extracted;
		}
	}
	if (!sync && typeof options.lazy === "boolean") spec.lazy = options.lazy;
	if (typeof options.detached === "boolean") spec.detached = options.detached;
	const uid = options.uid;
	if (uid !== undefined && uid !== null) spec.uid = integerOption(uid, "uid", -2147483648, 2147483647);
	const gid = options.gid;
	if (gid !== undefined && gid !== null) spec.gid = integerOption(gid, "gid", -2147483648, 2147483647);
	// Ignored where cgroups don't exist, like `windowsHide` on POSIX.
	if (sys.platform === "linux") {
		const cgroup = options.cgroup;
		if (cgroup !== undefined && cgroup !== null) spec.cgroup = readCgroup(cgroup);
	}
	const timeout = options.timeout;
	if (timeout !== undefined && timeout !== null) {
		if (typeof timeout === "number" && Number.isNaN(timeout)) throw outOfRange("timeout", "a non-negative integer", timeout);
		if (!(typeof timeout === "number" && timeout === Infinity)) {
			const ms = integerOption(timeout, "timeout", 0, Number.MAX_SAFE_INTEGER);
			if (ms > 0) spec.timeout = Number(BigInt.asUintN(32, BigInt(ms)) & 0x7fffffffn);
		}
	}
	if (options.killSignal !== undefined) {
		const killSignal = signalFromJS(options.killSignal);
		if (killSignal === 0) throw codedError("ERR_UNKNOWN_SIGNAL", "Unknown signal: 0", TypeError);
		spec.killSignal = killSignal;
	}
	const maxBuffer = options.maxBuffer;
	if (typeof maxBuffer === "number" && Number.isFinite(maxBuffer)) {
		const value = Math.trunc(maxBuffer);
		if (value > 0 && spec.stdio.some((entry, i) => i < 3 && isPiped(entry))) spec.maxBuffer = value;
	}
	if (!sync) {
		const terminal = truthy(options, "terminal");
		if (terminal !== undefined) {
			if (terminal instanceof Terminal) {
				if (terminal.closed) throw invalidArguments("terminal is closed");
				if (terminal[kInlineSpawned]) throw invalidArguments("terminal was created inline by a previous spawn and cannot be reused");
				if (terminal[kSlaveFd] < 0) throw invalidArguments("terminal slave fd is no longer valid");
				spec.terminal = terminal;
			} else if (typeof terminal === "object" || typeof terminal === "function") {
				spec.terminal = Terminal.fromSpawnOptions(terminal);
				spec.terminalInline = true;
			} else throw invalidArguments("terminal must be a Terminal object or options object");
			const slave = spec.terminal[kSlaveFd];
			spec.stdio = [{ kind: "fd", fd: slave }, { kind: "fd", fd: slave }, { kind: "fd", fd: slave }];
		}
	}
	if (!overrideEnv) spec.env = inheritedEnv();
	return spec;
}

/** `CgroupTarget::from_js`. */
function readCgroup(value: unknown): { path: string } | { fd: number } {
	if (typeof value === "number") {
		if (Number.isNaN(value)) throw outOfRange("cgroup", "an integer", value);
		return { fd: integerOption(value, "cgroup", 0, 2147483647) };
	}
	if (typeof value === "string") {
		if (value.includes("\u0000")) throw invalidArgValue(`The property 'options.cgroup' must be a string without null bytes. Received ${quote(value)}`);
		return { path: value };
	}
	throw invalidArgumentTypeValue("cgroup", "string or number", value);
}

/** A system error blamed on the cgroup option: its path, or its descriptor. */
function cgroupError(code: number, syscall: string, target: { path: string } | { fd: number }): Error {
	if ("path" in target) return systemError(code, syscall, target.path);
	const err: Dynamic = systemError(code, syscall);
	err.fd = target.fd;
	return err;
}

/** Whether a cgroup directory is frozen (a frozen destination would park the child before exec). */
function cgroupFrozen(dirFd: number): boolean {
	const read = (name: string): string | undefined => {
		const fd: number = io.open(`/proc/self/fd/${dirFd}/${name}`, O_RDONLY, 0);
		if (fd < 0) return undefined;
		let text = "";
		for (;;) {
			const chunk = io.read(fd, CHUNK);
			if (chunk === null || typeof chunk === "number") break;
			text += Buffer.from(chunk.buffer, chunk.byteOffset, chunk.length).toString("latin1");
		}
		io.close(fd);
		return text;
	};
	const freeze = read("cgroup.freeze");
	if (freeze !== undefined) return freeze.startsWith("1") || (read("cgroup.events") ?? "").includes("frozen 1");
	const state = read("freezer.state");
	return state !== undefined && !state.startsWith("THAWED");
}

/** `CgroupTarget::open`: a close-on-exec directory descriptor of the target. */
function openCgroup(target: { path: string } | { fd: number }): number {
	const fd: number = "path" in target ? io.open(target.path, O_RDONLY | O_DIRECTORY, 0) : io.dup(target.fd);
	if (fd < 0) throw cgroupError(-fd, "path" in target ? "open" : "dup", target);
	if (cgroupFrozen(fd)) {
		io.close(fd);
		throw cgroupError(errno.EBUSY, "clone3", target);
	}
	return fd;
}

// ---------------------------------------------------------------------------------------
// Starting the child.
// ---------------------------------------------------------------------------------------

interface Started {
	pid: number;
	/** The libuv process handle, for `watchExit`/`processRef`. */
	process: number;
	/** The parent's pipe handle id of each piped stdio (0 when not piped). */
	parent: number[];
	/** The parent's descriptor of each extra pipe (null when none). */
	extra: (number | null)[];
	/** The parent's IPC pipe handle id (-1 when none). */
	ipc: number;
}

/** The child's stdio plan: a descriptor number per slot (or -1 for a closed one), `"pipe"`, or
 * `"ipc"`; libuv creates the pipe ends. */
interface SlotPlan {
	slots: (number | string)[];
	/** The slot index of the IPC channel (-1 when none). */
	ipcSlot: number;
}

/**
 * Describes every child descriptor. `"inherit"` and `"fd"` pass the child its own descriptor;
 * `"ignore"`/`"path"` open one into `opened` (the caller closes those after the child starts);
 * pipes — the stdio ones and the IPC channel — are left to libuv.
 */
function buildSlots(spec: Spawn, opened: number[]): SlotPlan {
	const open = (path: string, flags: number): number => {
		const fd: number = io.open(path, flags, 0o664);
		if (fd < 0) {
			for (const held of opened) io.close(held);
			if (spec.terminalInline) spec.terminal?.close();
			throw systemError(-fd, "open", path);
		}
		opened.push(fd);
		return fd;
	};
	const slots: (number | string)[] = [];
	const extras = spec.extra.slice();
	if (spec.ipc !== null && !extras.some(entry => entry.kind === "ipc")) extras.push({ kind: "ipc" });
	let ipcSlot = -1;
	for (let i = 0; i < 3; i++) {
		const entry = spec.stdio[i];
		switch (entry.kind) {
			case "inherit":
				slots.push(i);
				break;
			case "ignore":
				slots.push(open("/dev/null", i === 0 ? O_RDONLY : O_WRONLY));
				break;
			case "fd":
				slots.push(entry.fd);
				break;
			case "path":
				slots.push(open(entry.path, i === 0 ? O_RDONLY : O_WRONLY | O_CREAT | O_TRUNC));
				break;
			default:
				slots.push("pipe");
		}
	}
	for (let j = 0; j < extras.length; j++) {
		const entry = extras[j];
		const target = 3 + j;
		switch (entry.kind) {
			case "inherit":
				slots.push(target);
				break;
			case "fd":
				slots.push(entry.fd);
				break;
			case "path":
				slots.push(open(entry.path, O_WRONLY | O_CREAT | O_TRUNC));
				break;
			case "ignore":
				slots.push(-1);
				break;
			case "ipc":
				if (spec.ipc !== null && ipcSlot < 0) {
					ipcSlot = target;
					slots.push("ipc");
					spec.env.push(`NODE_CHANNEL_FD=${target}`, `NODE_CHANNEL_SERIALIZATION_MODE=${spec.serialization}`);
				} else slots.push("pipe");
				break;
			default:
				slots.push("pipe");
		}
	}
	return { slots, ipcSlot };
}

/** Opens the child's ends, starts it through libuv, and returns the handles the parent keeps. */
function start(spec: Spawn): Started {
	const opened: number[] = [];
	const { slots, ipcSlot } = buildSlots(spec, opened);
	let cgroupFd = -1;
	if (spec.cgroup !== undefined) {
		try {
			cgroupFd = openCgroup(spec.cgroup);
		} catch (error) {
			for (const fd of opened) io.close(fd);
			if (spec.terminalInline) spec.terminal?.close();
			throw error;
		}
		opened.push(cgroupFd);
	}
	flushPythonStdio();
	const detached = spec.detached || spec.terminal !== null;
	const result: number | number[] = io.spawn(
		spec.file,
		spec.argv,
		spec.env,
		spec.cwd ?? null,
		slots,
		detached,
		spec.uid ?? null,
		spec.gid ?? null,
		cgroupFd,
	);
	for (const fd of opened) io.close(fd);
	opened.length = 0;
	if (typeof result === "number") {
		const pid = result;
		if (spec.terminalInline) spec.terminal?.close();
		if (pid < 0 && spec.cgroup !== undefined && (-pid & CGROUP_FAILURE) !== 0) {
			throw cgroupError(-pid & ~CGROUP_FAILURE, "clone3", spec.cgroup);
		}
		const code = -pid;
		const display = spec.argv[0];
		if (code === errno.EACCES || code === errno.ENOENT || code === errno.EPERM || code === errno.EISDIR || code === errno.ENOTDIR || code === errno.EMFILE || code === errno.ENFILE) {
			throw systemError(code, "posix_spawn", display);
		}
		throw systemError(code, "posix_spawn");
	}
	const handles = result;
	const parent = [-1, -1, -1];
	for (let i = 0; i < 3; i++) parent[i] = handles[2 + i] ?? 0;
	const extra: (number | null)[] = [];
	for (let j = 0; j < slots.length - 3; j++) {
		const slot = 3 + j;
		const handle = handles[2 + slot] ?? 0;
		extra.push(handle > 0 && slot !== ipcSlot ? io.pipeFd(handle) : null);
	}
	const ipc = ipcSlot >= 0 ? handles[2 + ipcSlot] ?? 0 : -1;
	return { pid: handles[0], process: handles[1], parent, extra, ipc };
}

// ---------------------------------------------------------------------------------------
// Output.
// ---------------------------------------------------------------------------------------

/** Reads a child's stdout or stderr: into a buffer until `stream()` is asked for, then into it. */
class PipeReader {
	#handle: number;
	#reading = false;
	#chunks: Uint8Array[] = [];
	#size = 0;
	#done = false;
	#error: Error | null = null;
	#controller: Dynamic = null;
	#refed = true;
	#limit: number;
	#onOverflow: () => void;

	constructor(handle: number, limit: number, lazy: boolean, onOverflow: () => void) {
		this.#handle = handle;
		this.#limit = limit;
		this.#onOverflow = onOverflow;
		if (!lazy) this.#watch();
	}

	#watch(): void {
		if (this.#reading || this.#done) return;
		this.#reading = true;
		io.pipeRead(this.#handle, (chunk: Uint8Array | number | null) => this.#onChunk(chunk));
		if (!this.#refed) io.pipeRef(this.#handle, false);
	}

	/** One read report: bytes, end of file (`null`) or a negative errno. */
	#onChunk(chunk: Uint8Array | number | null): void {
		if (this.#done) return;
		if (typeof chunk === "number") {
			this.#error = systemError(-chunk, "read");
			this.#finish();
			return;
		}
		if (chunk === null) {
			this.#finish();
			return;
		}
		this.#size += chunk.length;
		if (this.#controller !== null) this.#controller.enqueue(chunk);
		else this.#chunks.push(chunk);
		if (this.#limit > 0 && this.#size > this.#limit) {
			this.#limit = 0;
			this.#onOverflow();
		}
	}

	/** Stops waiting for end of file (a killed child's grandchild may hold the pipe). */
	close(): void {
		this.#finish();
	}

	ref(): void {
		this.#refed = true;
		if (this.#reading) io.pipeRef(this.#handle, true);
	}

	unref(): void {
		this.#refed = false;
		if (this.#reading) io.pipeRef(this.#handle, false);
	}

	/** The output as a `ReadableStream`: what was buffered, then the rest as it arrives. */
	stream(): Dynamic {
		const reader = this;
		return new ReadableStream({
			type: "bytes",
			start(controller: Dynamic) {
				for (const chunk of reader.#chunks) controller.enqueue(chunk);
				reader.#chunks = [];
				if (reader.#done) {
					if (reader.#error !== null) controller.error(reader.#error);
					else controller.close();
					return;
				}
				reader.#controller = controller;
				reader.#watch();
			},
			cancel() {
				reader.#controller = null;
				reader.#finish();
			},
		});
	}

	#finish(): void {
		if (this.#done) return;
		this.#done = true;
		if (this.#reading) {
			io.pipeReadStop(this.#handle);
			this.#reading = false;
		}
		io.pipeClose(this.#handle);
		const controller = this.#controller;
		this.#controller = null;
		if (controller !== null) {
			if (this.#error !== null) controller.error(this.#error);
			else controller.close();
		}
	}
}

/** `ResourceUsage`: getters over a child's `rusage` (src/runtime/api/bun/subprocess/ResourceUsage.rs). */
class ResourceUsage {
	#usage: number[];
	#contextSwitches: Dynamic = null;
	#cpuTime: Dynamic = null;
	#ops: Dynamic = null;

	constructor(token: symbol, usage: number[]) {
		if (token !== kInternal) throw new TypeError("Illegal constructor");
		this.#usage = usage;
	}

	get contextSwitches(): Dynamic {
		if (this.#contextSwitches === null) {
			this.#contextSwitches = Object.assign(Object.create(null), { voluntary: this.#usage[14], involuntary: this.#usage[15] });
		}
		return this.#contextSwitches;
	}

	get cpuTime(): Dynamic {
		if (this.#cpuTime === null) {
			const user = BigInt(this.#usage[0]);
			const system = BigInt(this.#usage[1]);
			this.#cpuTime = Object.assign(Object.create(null), { user, system, total: user + system });
		}
		return this.#cpuTime;
	}

	get maxRSS(): number {
		return this.#usage[2];
	}

	get messages(): Dynamic {
		return Object.assign(Object.create(null), { sent: this.#usage[11], received: this.#usage[12] });
	}

	get ops(): Dynamic {
		if (this.#ops === null) this.#ops = Object.assign(Object.create(null), { in: this.#usage[9], out: this.#usage[10] });
		return this.#ops;
	}

	get shmSize(): number {
		return this.#usage[3];
	}

	get signalCount(): number {
		return this.#usage[13];
	}

	get swapCount(): number {
		return this.#usage[8];
	}

	get [Symbol.toStringTag](): string {
		return "ResourceUsage";
	}
}
delete (ResourceUsage.prototype as Dynamic).constructor;

const kInternal = Symbol("bun.spawn.internal");

/** `[code | null, signal, errno, ...rusage]` from `watchExit`/`runSync`. */
type ExitInfo = [number | null, number, number, ...number[]];

/** The exit code `exited` resolves with: the code, or 128 + the signal. */
function exitNumber(info: ExitInfo): number {
	return info[0] !== null ? info[0] : 128 + info[1];
}

// ---------------------------------------------------------------------------------------
// Subprocess.
// ---------------------------------------------------------------------------------------

type StdinState =
	| { kind: "none" }
	| { kind: "fd"; fd: number }
	| { kind: "sink"; sink: FileSink; closed: boolean }
	| { kind: "buffer"; sink: FileSink; closed: boolean }
	| { kind: "stream"; stream: Dynamic; sink: FileSink; closed: boolean };

type OutputState = { kind: "none" } | { kind: "fd"; fd: number } | { kind: "pipe"; reader: PipeReader };

export class Subprocess {
	#pid: number;
	#exitToken = 0;
	#status: ExitInfo | null = null;
	#exitedPromise: Dynamic = null;
	#stdin: StdinState;
	#stdout: OutputState;
	#stderr: OutputState;
	#stdoutValue: Dynamic = kInternal;
	#stderrValue: Dynamic = kInternal;
	#stdinObserved = false;
	#extra: (number | null)[];
	#killSignal: number;
	#onExit: Callback | null;
	#onDisconnect: Callback | null;
	#ipcCallback: Callback | null;
	#ipc: IpcChannel | null = null;
	#timer: Dynamic = null;
	#signal: AbortSignal | null = null;
	#onAbort: (() => void) | null = null;
	#terminal: Terminal | null;
	#ownsTerminal: boolean;
	/** The child was killed for a timeout, `maxBuffer` or an abort: stop waiting for end of file. */
	#boundedWait = false;

	constructor(token: symbol, spec: Spawn, started: Started) {
		if (token !== kInternal) throw new TypeError("Illegal constructor");
		this.#pid = started.pid;
		this.#extra = started.extra;
		this.#killSignal = spec.killSignal;
		this.#onExit = spec.onExit;
		this.#onDisconnect = spec.onDisconnect;
		this.#ipcCallback = spec.ipc;
		this.#terminal = spec.terminal;
		this.#ownsTerminal = spec.terminalInline;
		if (spec.terminalInline) spec.terminal?.[kMarkInlineSpawned]();
		const stdin = spec.stdio[0];
		const stdinHandle = started.parent[0];
		if (stdin.kind === "fd") this.#stdin = { kind: "fd", fd: stdin.fd };
		else if (stdinHandle <= 0) this.#stdin = { kind: "none" };
		else {
			const sink = FileSink.createHandle(stdinHandle, () => {
				if ("closed" in this.#stdin) this.#stdin.closed = true;
			});
			if (stdin.kind === "bytes") {
				this.#stdin = { kind: "buffer", sink, closed: false };
				const result = sink.write(stdin.bytes);
				if (result instanceof Promise) result.then(() => sink.end(), () => {});
				else sink.end();
			} else if (stdin.kind === "stream") {
				this.#stdin = { kind: "stream", stream: stdin.stream, sink, closed: false };
				pumpStream(stdin.stream, sink);
			} else this.#stdin = { kind: "sink", sink, closed: false };
		}
		this.#stdout = this.#output(spec, started, 1);
		this.#stderr = this.#output(spec, started, 2);
		if (started.ipc >= 0) {
			this.#ipc = new IpcChannel(started.ipc, spec.serialization, {
				message: (message: unknown, internal: boolean) => {
					if (!internal) this.#ipcCallback?.call(this, message, this, undefined);
				},
				close: () => {
					const callback = this.#onDisconnect;
					this.#onDisconnect = null;
					callback?.call(this, true);
				},
			});
		}
		this.#exitToken = io.watchExit(started.process, (info: ExitInfo) => this.#exited(info));
		if (spec.timeout !== undefined) {
			this.#timer = setTimeout(() => {
				this.#timer = null;
				if (this.#status !== null) return;
				this.#boundedWait = true;
				this.#tryKill(this.#killSignal);
			}, spec.timeout);
		}
		if (spec.signal !== null) {
			const signal = spec.signal;
			this.#signal = signal;
			this.#onAbort = () => {
				this.#boundedWait = true;
				this.#tryKill(this.#killSignal);
			};
			signal.addEventListener("abort", this.#onAbort, { once: true });
		}
	}

	#output(spec: Spawn, started: Started, i: 1 | 2): OutputState {
		const entry = spec.stdio[i];
		if (entry.kind === "fd") return { kind: "fd", fd: entry.fd };
		const handle = started.parent[i];
		if (handle <= 0) return { kind: "none" };
		const reader = new PipeReader(handle, spec.maxBuffer ?? 0, spec.lazy, () => {
			this.#boundedWait = true;
			this.#tryKill(this.#killSignal);
		});
		return { kind: "pipe", reader };
	}

	get pid(): number {
		return this.#pid;
	}

	get stdin(): Dynamic {
		if (this.#terminal !== null) return null;
		this.#stdinObserved = true;
		const stdin = this.#stdin;
		switch (stdin.kind) {
			case "fd":
				return stdin.fd;
			case "sink":
				return stdin.sink;
			case "stream":
				return stdin.stream;
			default:
				return undefined;
		}
	}

	get writable(): Dynamic {
		return this.stdin;
	}

	get stdout(): Dynamic {
		if (this.#terminal !== null) return null;
		if (this.#stdoutValue === kInternal) this.#stdoutValue = outputValue(this.#stdout);
		return this.#stdoutValue;
	}

	get readable(): Dynamic {
		return this.stdout;
	}

	get stderr(): Dynamic {
		if (this.#terminal !== null) return null;
		if (this.#stderrValue === kInternal) this.#stderrValue = outputValue(this.#stderr);
		return this.#stderrValue;
	}

	get stdio(): (number | null)[] {
		return [null, null, null, ...this.#extra];
	}

	get terminal(): Terminal | undefined {
		return this.#terminal ?? undefined;
	}

	get exitCode(): number | null {
		const status = this.#status;
		return status !== null && status[2] === 0 ? status[0] : null;
	}

	get signalCode(): string | number | null {
		const status = this.#status;
		return status !== null && status[2] === 0 && status[0] === null ? signalValue(status[1]) : null;
	}

	get killed(): boolean {
		return this.#status !== null && this.#status[2] === 0;
	}

	get connected(): boolean {
		return this.#ipc !== null && this.#ipc.connected;
	}

	get exited(): Promise<number> {
		if (this.#exitedPromise !== null) return this.#exitedPromise.promise;
		const status = this.#status;
		if (status !== null) {
			if (status[2] !== 0) return Promise.reject(systemError(status[2], "waitpid"));
			return Promise.resolve(exitNumber(status));
		}
		this.#exitedPromise = Promise.withResolvers<number>();
		return this.#exitedPromise.promise;
	}

	kill(signal?: unknown): void {
		const number = signalFromJS(signal);
		const failure = this.#tryKill(number);
		if (failure !== 0) throw systemError(failure, "kill");
	}

	ref(): void {
		if (this.#exitToken !== 0) io.processRef(this.#exitToken, true);
		if (!this.#stdinObserved && "sink" in this.#stdin) this.#stdin.sink.ref();
		if (this.#stdoutValue === kInternal && this.#stdout.kind === "pipe") this.#stdout.reader.ref();
		if (this.#stderrValue === kInternal && this.#stderr.kind === "pipe") this.#stderr.reader.ref();
	}

	unref(): void {
		if (this.#exitToken !== 0) io.processRef(this.#exitToken, false);
		if (!this.#stdinObserved && "sink" in this.#stdin) this.#stdin.sink.unref();
		if (this.#stdoutValue === kInternal && this.#stdout.kind === "pipe") this.#stdout.reader.unref();
		if (this.#stderrValue === kInternal && this.#stderr.kind === "pipe") this.#stderr.reader.unref();
	}

	resourceUsage(): ResourceUsage | undefined {
		const status = this.#status;
		if (status === null) return undefined;
		return new ResourceUsage(kInternal, status.slice(3) as number[]);
	}

	send(...args: Dynamic[]): boolean {
		const [message, internal, callback] = sendArguments(args);
		const ipc = this.#ipc;
		if (ipc === null || !ipc.connected) {
			const error = channelClosed(
				this.#status !== null
					? "Subprocess.send() cannot be used after the process has exited."
					: "Subprocess.send() can only be used if an IPC channel is open.",
			);
			if (callback !== null) {
				loop.nextTick(callback, error);
				return false;
			}
			throw error;
		}
		validateMessage(message);
		return ipc.send(message, internal, callback);
	}

	disconnect(): void {
		this.#ipc?.disconnect();
	}

	[Symbol.asyncDispose](): Promise<number> | undefined {
		if (this.#status !== null) return undefined;
		if ("sink" in this.#stdin) this.#stdin.sink.unref();
		if (this.#stdout.kind === "pipe") this.#stdout.reader.unref();
		if (this.#stderr.kind === "pipe") this.#stderr.reader.unref();
		const failure = this.#tryKill(this.#killSignal);
		if (failure !== 0) throw systemError(failure, "kill");
		return this.exited;
	}

	get [Symbol.toStringTag](): string {
		return "Subprocess";
	}

	/** `try_kill`: 0, or the errno of a failed `kill(2)`; a no-op once the child exited. */
	#tryKill(signal: number): number {
		if (this.#status !== null) return 0;
		const result: number = io.kill(this.#pid, signal);
		return result < 0 && -result !== errno.ESRCH ? -result : 0;
	}

	/** `on_process_exit`. */
	#exited(info: ExitInfo): void {
		this.#status = info;
		this.#exitToken = 0;
		if (this.#timer !== null) {
			clearTimeout(this.#timer);
			this.#timer = null;
		}
		if (this.#signal !== null && this.#onAbort !== null) this.#signal.removeEventListener("abort", this.#onAbort);
		this.#signal = null;
		this.#onAbort = null;
		try {
			// The terminal's `data` and `exit` callbacks may run (and throw) here.
			if (this.#ownsTerminal) this.#terminal?.[kChildExited]();
		} finally {
			this.#settle(info);
		}
	}

	/**
	 * Ends stdin, drains the outputs, settles `exited` and schedules the IPC disconnect before
	 * `onExit` runs, so a throwing callback leaves nothing pending.
	 */
	#settle(info: ExitInfo): void {
		if ("sink" in this.#stdin && !this.#stdin.closed) this.#stdin.sink[kProcessExited]();
		for (const output of [this.#stdout, this.#stderr]) {
			if (output.kind !== "pipe") continue;
			if (this.#boundedWait) output.reader.close();
		}
		const exited = this.#exitedPromise;
		if (exited !== null) {
			this.#exitedPromise = null;
			if (info[2] !== 0) exited.reject(systemError(info[2], "waitpid"));
			else exited.resolve(exitNumber(info));
			loop.runMicrotasks();
		}
		if (this.#ipc !== null) {
			const ipc = this.#ipc;
			loop.nextTick(() => ipc.disconnect());
		}
		const onExit = this.#onExit;
		this.#onExit = null;
		if (onExit !== null) {
			const error = info[2] !== 0 ? systemError(info[2], "waitpid") : undefined;
			onExit.call(this, this, this.exitCode, this.signalCode, error);
		}
	}
}
delete (Subprocess.prototype as Dynamic).constructor;

/** `Readable::to_js`: the stream of a pipe, the number of a passed descriptor, else undefined. */
function outputValue(output: OutputState): Dynamic {
	if (output.kind === "fd") return output.fd;
	if (output.kind === "pipe") return output.reader.stream();
	return undefined;
}

/** Copies a `ReadableStream` given as stdin into the child's pipe, then ends it. */
async function pumpStream(stream: Dynamic, sink: FileSink): Promise<void> {
	const reader = stream.getReader();
	try {
		for (;;) {
			const { done, value } = await reader.read();
			if (done) break;
			if (value === undefined || value === null) continue;
			const result = sink.write(value);
			if (result === true) {
				await reader.cancel();
				return;
			}
			if (result instanceof Promise) await result;
		}
		await sink.end();
	} catch (error) {
		try {
			await reader.cancel(error);
		} catch {}
		try {
			sink.end();
		} catch {}
	} finally {
		reader.releaseLock();
	}
}

// ---------------------------------------------------------------------------------------
// Entry points.
// ---------------------------------------------------------------------------------------

export function spawn(cmd?: unknown, options: unknown = undefined): Subprocess {
	const spec = readOptions(false, cmd, options);
	const started = start(spec);
	return new Subprocess(kInternal, spec, started);
}

/** The result object of `spawnSync`, with Bun's property order. */
export function spawnSync(cmd?: unknown, options: unknown = undefined): Dynamic {
	const spec = readOptions(true, cmd, options);
	if (spec.stdio[0].kind === "pipe") spec.stdio[0] = { kind: "ignore" };
	const opened: number[] = [];
	const { slots } = buildSlots(spec, opened);
	let cgroupFd = -1;
	if (spec.cgroup !== undefined) {
		try {
			cgroupFd = openCgroup(spec.cgroup);
		} catch (error) {
			for (const fd of opened) io.close(fd);
			throw error;
		}
		opened.push(cgroupFd);
	}
	const stdin = spec.stdio[0];
	flushPythonStdio();
	const outcome: number | number[] = io.runSync(
		spec.file,
		spec.argv,
		spec.env,
		spec.cwd ?? null,
		slots,
		stdin.kind === "bytes" ? stdin.bytes : undefined,
		spec.timeout ?? -1,
		spec.maxBuffer ?? -1,
		spec.killSignal,
		spec.uid ?? null,
		spec.gid ?? null,
		cgroupFd,
	);
	for (const fd of opened) io.close(fd);
	opened.length = 0;
	if (typeof outcome === "number") {
		const code = -outcome;
		if (spec.cgroup !== undefined && (code & CGROUP_FAILURE) !== 0) throw cgroupError(code & ~CGROUP_FAILURE, "clone3", spec.cgroup);
		const display = spec.argv[0];
		if (code === errno.EACCES || code === errno.ENOENT || code === errno.EPERM || code === errno.EISDIR || code === errno.ENOTDIR || code === errno.EMFILE || code === errno.ENFILE) {
			throw systemError(code, "posix_spawn", display);
		}
		throw systemError(code, "posix_spawn");
	}
	const [status, stdout, stderr, timedOut, overflow, pid] = outcome as [ExitInfo, Uint8Array | undefined, Uint8Array | undefined, boolean, number, number];
	if (status[2] !== 0) throw systemError(status[2], "waitpid");
	const exitCode = status[0];
	const result: Dynamic = {};
	result.exitCode = exitCode;
	if (exitCode === null) result.signalCode = signalValue(status[1]);
	result.stdout = syncOutput(spec.stdio[1], stdout);
	result.stderr = syncOutput(spec.stdio[2], stderr);
	result.success = exitCode === 0;
	result.resourceUsage = new ResourceUsage(kInternal, status.slice(3) as number[]);
	if (spec.timeout !== undefined) result.exitedDueToTimeout = timedOut;
	if (spec.maxBuffer !== undefined) result.exitedDueToMaxBuffer = overflow !== 0;
	result.pid = pid;
	return result;
}

/** `to_buffered_value`: a Buffer of the collected output, the descriptor number, or undefined. */
function syncOutput(stdio: Stdio, bytes: Uint8Array | undefined): Dynamic {
	if (stdio.kind === "fd") return stdio.fd;
	if (bytes === undefined) return undefined;
	return Buffer.from(bytes.buffer, bytes.byteOffset, bytes.length);
}


export default { spawn, spawnSync, Subprocess, signalFromJS, kFileReference };
