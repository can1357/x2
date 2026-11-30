// node:child_process — spawning processes (Node.js lib/child_process.js and
// lib/internal/child_process.js).
//
// Processes share `_posixsubprocess`'s launch code with Python's `subprocess` without
// importing it. Pipes come from `pipe(2)`; spawn errors are returned directly on macOS,
// fork/exec failures come back through CPython's error-pipe protocol, the program is looked up
// on the child environment's PATH as libuv does, and the child restores default signal
// dispositions. The synchronous functions multiplex the pipes with `select` and honour
// `input`, `timeout`, `killSignal` and `maxBuffer` like Node's SyncProcessRunner (on a
// timeout or overflow the child is killed and the pipes are closed). The asynchronous
// functions wrap the parent's pipe ends in `internal:fd-stream` readers and writers and wait
// for the exit status on a helper thread (`internal:fd-stream` BlockingWorker); a host work
// reference keeps the loop alive while the child runs (`ref()`/`unref()`).
//
// Not provided: `fork` and the `'ipc'` stdio channel (no IPC transport), and child
// descriptors above 2 other than passing a descriptor through under its own number.

import * as builtins from "py:builtins";
import { OSError } from "py:builtins";
import * as errno from "py:errno";
import * as posix from "py:posix";
import * as pyos from "py:os";
import * as select from "py:select";
import * as sys from "py:sys";
import { _node_spawn as nodeSpawn } from "py:_posixsubprocess";
import { nextTick } from "internal:loop";
import { Buffer } from "node:buffer";
import { EventEmitter } from "node:events";
import { constants as osConstants } from "node:os";
import process from "node:process";
import { AbortError, codedError, invalidArgType, invalidArgValue, outOfRange, unknownEncoding, unknownSignal, uvErrmapGet } from "internal:errors";
import { isInt32, validateAbortSignal, validateBoolean, validateFunction, validateObject, validateString } from "internal:validators";
import { BlockingWorker, FdReadable, FdWritable, chunkBytes, closeQuietly, errnoException, normalizeEncoding } from "internal:fd-stream";
import { MapPrototypeHas, MapPrototypeSet, ObjectDefineProperty, SymbolFor } from "internal:primordials";

/** A JS or Python value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;
type StdioEntry = string | number | null | undefined | { fd?: number };

const MAX_BUFFER = 1024 * 1024;
const CHUNK = 65536;
/** How often `spawnSync` checks a pipeless child for exit while a timeout runs. */
const EXIT_POLL_MS = 5;

const signals: { [name: string]: number } = osConstants.signals;
/** Signal number → canonical name (the first name of a number, as libuv's `signo_string`). */
const signalNames = new Map<number, string>();
for (const name in signals) {
	if (!MapPrototypeHas(signalNames, signals[name])) MapPrototypeSet(signalNames, signals[name], name);
}

function convertToValidSignal(signal: unknown): number {
	if (typeof signal === "number" && signalNames.has(signal)) return signal;
	if (typeof signal === "string") {
		const number = signals[signal.toUpperCase()];
		if (number !== undefined) return number;
	}
	throw unknownSignal(signal);
}

function sanitizeKillSignal(killSignal: unknown): number {
	if (typeof killSignal === "string" || typeof killSignal === "number") return convertToValidSignal(killSignal);
	if (killSignal != null) throw invalidArgType("options.killSignal", ["string", "number"], killSignal);
	return signals.SIGTERM;
}

function validateTimeout(timeout: unknown): void {
	if (timeout != null && !(Number.isInteger(timeout) && (timeout as number) >= 0)) throw outOfRange("timeout", "an unsigned integer", timeout);
}

function validateMaxBuffer(maxBuffer: unknown): void {
	if (maxBuffer != null && !(typeof maxBuffer === "number" && maxBuffer >= 0)) {
		throw outOfRange("options.maxBuffer", "a positive number", maxBuffer);
	}
}

function validateArgumentNullCheck(arg: unknown, name: string): void {
	if (typeof arg === "string" && arg.includes("\u0000")) throw invalidArgValue(name, arg, "must be a string without null bytes");
}

/** `${syscall} ${code}` error for a POSIX errno (Node's ErrnoException), with the spawn details. */
function spawnError(errnoValue: number, syscall: string, path: string, spawnargs: string[]): Error {
	const [code] = uvErrmapGet(errnoValue);
	const err: Dynamic = new Error(`${syscall} ${code}`);
	err.errno = -errnoValue;
	err.code = code;
	err.syscall = syscall;
	err.path = path;
	err.spawnargs = spawnargs;
	return err;
}

/** A string path from `options.cwd` (string, Buffer or `file:` URL). */
function validatedPath(value: Dynamic, name: string): string {
	let path: string;
	if (typeof value === "string") path = value;
	else if (value instanceof Uint8Array) path = Buffer.from(value).toString();
	else if (value !== null && typeof value === "object" && typeof value.href === "string" && typeof value.pathname === "string") {
		if (value.protocol !== "file:") throw codedError("ERR_INVALID_URL_SCHEME", "The URL must be of scheme file", TypeError);
		if (value.hostname !== "") {
			throw codedError("ERR_INVALID_FILE_URL_HOST", `File URL host must be "localhost" or empty on ${process.platform}`, TypeError);
		}
		if (/%2f/i.test(value.pathname)) {
			throw codedError("ERR_INVALID_FILE_URL_PATH", "File URL path must not include encoded / characters", TypeError);
		}
		path = decodeURIComponent(value.pathname);
	} else throw invalidArgType(name, ["string", "Buffer", "URL"], value);
	validateArgumentNullCheck(path, name);
	return path;
}

interface NormalizedSpawn {
	file: string;
	args: string[];
	envPairs: string[];
	cwd: string | undefined;
	detached: boolean;
	uid: number | undefined;
	gid: number | undefined;
	stdio: Dynamic;
	options: Dynamic;
}

function normalizeSpawnArguments(file: unknown, args: unknown, options: unknown): NormalizedSpawn {
	validateString(file, "file");
	validateArgumentNullCheck(file, "file");
	if (file.length === 0) throw invalidArgValue("file", file, "cannot be empty");
	let argv: string[];
	if (Array.isArray(args)) argv = args.slice();
	else if (args == null) argv = [];
	else if (typeof args !== "object") throw invalidArgType("args", "object", args);
	else {
		options = args;
		argv = [];
	}
	for (let i = 0; i < argv.length; i++) validateArgumentNullCheck(argv[i], `args[${i}]`);
	if (options === undefined) options = {};
	else validateObject(options, "options");
	const opts: Dynamic = { ...(options as object) };
	const cwd = opts.cwd != null ? validatedPath(opts.cwd, "options.cwd") : undefined;
	if (opts.detached != null) validateBoolean(opts.detached, "options.detached");
	if (opts.uid != null && !isInt32(opts.uid)) throw invalidArgType("options.uid", "int32", opts.uid);
	if (opts.gid != null && !isInt32(opts.gid)) throw invalidArgType("options.gid", "int32", opts.gid);
	if (opts.shell != null && typeof opts.shell !== "boolean" && typeof opts.shell !== "string") {
		throw invalidArgType("options.shell", ["boolean", "string"], opts.shell);
	}
	if (opts.argv0 != null) {
		validateString(opts.argv0, "options.argv0");
		validateArgumentNullCheck(opts.argv0, "options.argv0");
	}
	if (opts.windowsHide != null) validateBoolean(opts.windowsHide, "options.windowsHide");
	if (opts.windowsVerbatimArguments != null) validateBoolean(opts.windowsVerbatimArguments, "options.windowsVerbatimArguments");
	let program = file;
	if (opts.shell) {
		validateArgumentNullCheck(opts.shell, "options.shell");
		const command = [program, ...argv].join(" ");
		program = typeof opts.shell === "string" ? opts.shell : "/bin/sh";
		argv = ["-c", command];
	}
	argv.unshift(typeof opts.argv0 === "string" ? opts.argv0 : program);
	const env = opts.env || process.env;
	const envPairs: string[] = [];
	for (const key in env) {
		const value = env[key];
		if (value !== undefined) {
			validateArgumentNullCheck(key, `options.env['${key}']`);
			validateArgumentNullCheck(value, `options.env['${key}']`);
			envPairs.push(`${key}=${value}`);
		}
	}
	return {
		file: program,
		args: argv,
		envPairs,
		cwd,
		detached: Boolean(opts.detached),
		uid: opts.uid ?? undefined,
		gid: opts.gid ?? undefined,
		stdio: opts.stdio,
		options: opts,
	};
}

/** `stdio` as an array with an entry for each of the three standard descriptors. */
function normalizeStdio(stdio: unknown): StdioEntry[] {
	let entries: StdioEntry[];
	if (typeof stdio === "string") {
		switch (stdio) {
			case "ignore":
			case "pipe":
			case "inherit":
			case "overlapped":
				entries = [stdio, stdio, stdio];
				break;
			default:
				throw invalidArgValue("stdio", stdio);
		}
	} else if (Array.isArray(stdio)) entries = stdio.slice();
	else throw invalidArgValue("stdio", stdio);
	while (entries.length < 3) entries.push(undefined);
	return entries;
}

/** The child's descriptors (`-1`: inherit) and the parent's pipe ends, per stdio index. */
interface Plumbing {
	child: number[];
	parent: (number | null)[];
	closeAfterSpawn: number[];
	passFds: number[];
}

function setupStdio(stdio: StdioEntry[]): Plumbing {
	const plumbing: Plumbing = { child: [-1, -1, -1], parent: [], closeAfterSpawn: [], passFds: [] };
	try {
		for (let i = 0; i < stdio.length; i++) {
			let entry = stdio[i];
			if (entry == null) entry = i < 3 ? "pipe" : "ignore";
			if (entry === "pipe" || entry === "overlapped") {
				if (i > 2) throw invalidArgValue("stdio", stdio, `cannot create a pipe for file descriptor ${i} (x2 supports pipes on descriptors 0-2)`);
				const [readEnd, writeEnd] = posix.pipe();
				const [childEnd, parentEnd] = i === 0 ? [readEnd, writeEnd] : [writeEnd, readEnd];
				plumbing.child[i] = childEnd;
				plumbing.parent[i] = parentEnd;
				plumbing.closeAfterSpawn.push(childEnd);
				continue;
			}
			plumbing.parent[i] = null;
			if (entry === "ignore") {
				if (i > 2) continue;
				const fd = posix.open("/dev/null", i === 0 ? posix.O_RDONLY : posix.O_WRONLY);
				plumbing.child[i] = fd;
				plumbing.closeAfterSpawn.push(fd);
				continue;
			}
			let fd: number;
			if (entry === "inherit") fd = i;
			else if (typeof entry === "number") fd = entry;
			else if (entry !== null && typeof entry === "object" && typeof entry.fd === "number") fd = entry.fd;
			else if (entry === "ipc") throw invalidArgValue("stdio", stdio, "includes 'ipc', which x2 does not support");
			else throw invalidArgValue("stdio", stdio);
			if (i < 3) plumbing.child[i] = fd === i ? -1 : fd;
			else if (fd === i) plumbing.passFds.push(fd);
			else throw invalidArgValue("stdio", stdio, `cannot map descriptor ${fd} to ${i} (x2 passes descriptors above 2 only under their own number)`);
		}
	} catch (err) {
		for (const fd of plumbing.closeAfterSpawn) closeQuietly(fd);
		for (const fd of plumbing.parent) if (fd !== null && fd !== undefined) closeQuietly(fd);
		throw err;
	}
	return plumbing;
}

/** Flushes Python's text streams so inherited descriptors see earlier output first. */
function flushPythonStdio(): void {
	for (const stream of [sys.stdout, sys.stderr]) {
		if (stream !== null) stream.flush();
	}
}

/** Starts the program; returns its pid, or the errno of a failed start (after reaping the child). */
function launch(spec: NormalizedSpawn, plumbing: Plumbing): number | { errno: number } {
	let path: string | undefined;
	for (const pair of spec.envPairs) {
		if (pair.startsWith("PATH=")) path = pair.slice(5);
	}
	const executables = spec.file.includes("/")
		? [spec.file]
		: pyos.get_exec_path(path === undefined ? {} : { PATH: path }).map((dir: string) => pyos.path.join(dir, spec.file));
	const [errRead, errWrite] = posix.pipe();
	const keep = [...new Set([...plumbing.passFds, errWrite])].sort((a, b) => a - b);
	const [p2cread, c2pwrite, errwrite] = plumbing.child;
	const parent = plumbing.parent;
	flushPythonStdio();
	let pid: number;
	try {
		pid = nodeSpawn(
			spec.args,
			executables,
			true,
			builtins.tuple(keep),
			spec.cwd ?? null,
			spec.envPairs,
			p2cread,
			parent[0] ?? -1,
			parent[1] ?? -1,
			c2pwrite,
			parent[2] ?? -1,
			errwrite,
			errRead,
			errWrite,
			true,
			spec.detached,
			-1,
			spec.gid ?? null,
			null,
			spec.uid ?? null,
			-1,
			null,
		);
	} catch (e) {
		closeQuietly(errRead);
		closeQuietly(errWrite);
		if (e instanceof OSError) return { errno: (e as Dynamic).errno };
		throw e;
	}
	closeQuietly(errWrite);
	if (pid < 0) {
		closeQuietly(errRead);
		return { errno: -pid };
	}
	let report = "";
	try {
		for (;;) {
			const data = posix.read(errRead, 50000);
			if (builtins.len(data) === 0) break;
			report += Buffer.from(data).toString("latin1");
		}
	} finally {
		closeQuietly(errRead);
	}
	if (report === "") return pid;
	posix.waitpid(pid, 0);
	const [, hex] = report.split(":");
	return { errno: Number.parseInt(hex, 16) || errno.EINVAL };
}

/** `waitpid` result → `[exitCode, signalName]` (one of them null). */
function exitStatus(status: number): [number | null, string | null] {
	const code: number = posix.waitstatus_to_exitcode(status);
	return code < 0 ? [null, signalNames.get(-code) ?? null] : [code, null];
}

export class ChildProcess extends EventEmitter {
	pid: number | undefined = undefined;
	exitCode: number | null = null;
	signalCode: string | null = null;
	killed = false;
	connected = false;
	spawnfile: string | null = null;
	spawnargs: string[] = [];
	stdin: FdWritable | null = null;
	stdout: FdReadable | null = null;
	stderr: FdReadable | null = null;
	stdio: (FdReadable | FdWritable | null)[] = [];
	#waiter = new BlockingWorker();
	#running = false;
	#closesNeeded = 1;
	#closesGot = 0;

	/** Starts the process for normalized options `{file, args, envPairs, cwd, stdio, detached, uid, gid}`. */
	spawn(options: Dynamic): void {
		validateObject(options, "options");
		validateString(options.file, "options.file");
		this.spawnfile = options.file;
		if (options.args === undefined) this.spawnargs = [];
		else if (!Array.isArray(options.args)) throw invalidArgType("options.args", "Array", options.args);
		else this.spawnargs = options.args;
		const spec: NormalizedSpawn = {
			file: options.file,
			args: this.spawnargs,
			envPairs: options.envPairs ?? [],
			cwd: options.cwd,
			detached: Boolean(options.detached),
			uid: options.uid,
			gid: options.gid,
			stdio: options.stdio,
			options,
		};
		const plumbing = setupStdio(normalizeStdio(options.stdio ?? "pipe"));
		let started: number | { errno: number };
		try {
			started = launch(spec, plumbing);
		} finally {
			for (const fd of plumbing.closeAfterSpawn) closeQuietly(fd);
		}
		if (typeof started !== "number") {
			for (const fd of plumbing.parent) if (fd !== null && fd !== undefined) closeQuietly(fd);
			const errnoValue = started.errno;
			this.stdio = plumbing.parent.map(() => null);
			nextTick(() => this.#onExit(-errnoValue, null));
			return;
		}
		this.pid = started;
		this.#running = true;
		this.stdio = plumbing.parent.map((fd, i) => {
			if (fd === null || fd === undefined) return null;
			if (i === 0) return new FdWritable(fd);
			const stream = new FdReadable(fd, { prefetch: true });
			this.#closesNeeded++;
			stream.on("close", () => this.#maybeClose());
			return stream;
		});
		this.stdin = (this.stdio[0] as FdWritable | null) ?? null;
		this.stdout = (this.stdio[1] as FdReadable | null) ?? null;
		this.stderr = (this.stdio[2] as FdReadable | null) ?? null;
		this.#watch(started);
		nextTick(() => this.emit("spawn"));
	}

	kill(sig?: number | string): boolean {
		const signal = sig === 0 ? 0 : convertToValidSignal(sig === undefined ? "SIGTERM" : sig);
		if (!this.#running || this.pid === undefined) return false;
		try {
			posix.kill(this.pid, signal);
		} catch (e) {
			if (!(e instanceof OSError)) throw e;
			const err = errnoException(e, "kill") as Error;
			const code = (e as Dynamic).errno;
			if (code === errno.ESRCH) return false;
			if (code === errno.EINVAL || code === errno.ENOSYS) throw err;
			this.emit("error", err);
			return false;
		}
		this.killed = true;
		return true;
	}

	ref(): void {
		this.#waiter.hold.ref();
	}

	unref(): void {
		this.#waiter.hold.unref();
	}

	[Symbol.dispose](): void {
		if (!this.killed) this.kill();
	}

	/** Waits for the exit status on a helper thread. */
	#watch(pid: number): void {
		this.#waiter.run(() => posix.waitpid(pid, 0)[1]).then((outcome) => {
			this.#waiter.stop();
			this.#running = false;
			if (outcome[1] !== null) {
				this.#onExit(-(outcome[1] as Dynamic).errno, null);
				return;
			}
			const [code, signal] = exitStatus(outcome[0]);
			this.#onExit(code, signal);
		});
	}

	#onExit(exitCode: number | null, signalCode: string | null): void {
		if (signalCode) this.signalCode = signalCode;
		else this.exitCode = exitCode;
		this.stdin?.destroy();
		if (exitCode !== null && exitCode < 0) {
			const syscall = this.spawnfile ? `spawn ${this.spawnfile}` : "spawn";
			this.emit("error", spawnError(-exitCode, syscall, this.spawnfile as string, this.spawnargs.slice(1)));
		} else {
			this.emit("exit", this.exitCode, this.signalCode);
		}
		nextTick(() => {
			for (const stream of this.stdio) {
				if (stream instanceof FdReadable && stream.readable && stream.listenerCount("readable") === 0) stream.resume();
			}
		});
		this.#maybeClose();
	}

	#maybeClose(): void {
		this.#closesGot++;
		if (this.#closesGot === this.#closesNeeded) this.emit("close", this.exitCode, this.signalCode);
	}
}

/** Starts `command` with `args`; returns the ChildProcess at once. */
export function spawn(file: string, args?: readonly string[] | Dynamic, options?: Dynamic): ChildProcess {
	const spec = normalizeSpawnArguments(file, args, options);
	const opts = spec.options;
	validateTimeout(opts.timeout);
	validateAbortSignal(opts.signal, "options.signal");
	const killSignal = sanitizeKillSignal(opts.killSignal);
	const child = new ChildProcess();
	child.spawn({
		file: spec.file,
		args: spec.args,
		envPairs: spec.envPairs,
		cwd: spec.cwd,
		detached: spec.detached,
		uid: spec.uid,
		gid: spec.gid,
		stdio: spec.stdio,
	});
	if (opts.timeout > 0) {
		let timer: Dynamic = setTimeout(() => {
			if (timer === null) return;
			timer = null;
			try {
				child.kill(killSignal);
			} catch (err) {
				child.emit("error", err);
			}
		}, opts.timeout);
		child.once("exit", () => {
			if (timer !== null) {
				clearTimeout(timer);
				timer = null;
			}
		});
	}
	if (opts.signal) {
		const signal = opts.signal;
		const onAbort = () => {
			try {
				if (child.kill(killSignal)) child.emit("error", new AbortError(undefined, { cause: signal.reason }));
			} catch (err) {
				child.emit("error", err);
			}
		};
		if (signal.aborted) nextTick(onAbort);
		else {
			signal.addEventListener("abort", onAbort, { once: true });
			child.once("exit", () => signal.removeEventListener("abort", onAbort));
		}
	}
	return child;
}

type ExecCallback = (error: Dynamic, stdout: string | Buffer, stderr: string | Buffer) => void;

function normalizeExecFileArgs(file: unknown, args: unknown, options: unknown, callback: unknown): { file: string; args: string[]; options: Dynamic; callback: ExecCallback | undefined } {
	let argv: string[];
	if (Array.isArray(args)) argv = args.slice();
	else if (args != null && typeof args === "object") {
		callback = options;
		options = args;
		argv = [];
	} else if (typeof args === "function") {
		callback = args;
		options = undefined;
		argv = [];
	} else if (args == null) argv = [];
	else throw invalidArgType("args", "object", args);
	if (typeof options === "function") {
		callback = options;
		options = undefined;
	} else if (options != null) validateObject(options, "options");
	if (callback != null) validateFunction(callback, "callback");
	if (options == null) options = {};
	validateString(file, "file");
	return { file, args: argv, options: options as Dynamic, callback: (callback ?? undefined) as ExecCallback | undefined };
}

/** Runs `file` with `args`, buffering its output for `callback(error, stdout, stderr)`. */
export function execFile(file: string, args?: Dynamic, options?: Dynamic, callback?: ExecCallback): ChildProcess {
	const normalized = normalizeExecFileArgs(file, args, options, callback);
	const opts = {
		encoding: "utf8",
		timeout: 0,
		maxBuffer: MAX_BUFFER,
		killSignal: "SIGTERM" as string | number,
		cwd: null,
		env: null,
		shell: false,
		...normalized.options,
	};
	const cb = normalized.callback;
	validateTimeout(opts.timeout);
	validateMaxBuffer(opts.maxBuffer);
	const killSignal = sanitizeKillSignal(opts.killSignal);
	const child = spawn(normalized.file, normalized.args, {
		cwd: opts.cwd,
		env: opts.env,
		gid: opts.gid,
		shell: opts.shell,
		signal: opts.signal,
		uid: opts.uid,
		windowsHide: Boolean(opts.windowsHide),
		windowsVerbatimArguments: Boolean(opts.windowsVerbatimArguments),
	});
	const encoding = opts.encoding === "buffer" || opts.encoding == null ? null : normalizeEncoding(opts.encoding);
	if (encoding === undefined) throw unknownEncoding(opts.encoding);
	const stdoutChunks: Buffer[] = [];
	const stderrChunks: Buffer[] = [];
	let stdoutLen = 0;
	let stderrLen = 0;
	let killed = false;
	let exited = false;
	let ex: Dynamic = null;
	let timer: Dynamic = null;
	const kill = () => {
		child.stdout?.destroy();
		child.stderr?.destroy();
		killed = true;
		try {
			child.kill(killSignal);
		} catch (e) {
			ex = e;
			exithandler(null, null);
		}
	};
	const exithandler = (code: number | null, signal: string | null) => {
		if (exited) return;
		exited = true;
		if (timer !== null) {
			clearTimeout(timer);
			timer = null;
		}
		if (cb === undefined) return;
		const stdout: string | Buffer = encoding === null ? Buffer.concat(stdoutChunks) : Buffer.concat(stdoutChunks).toString(encoding);
		const stderr: string | Buffer = encoding === null ? Buffer.concat(stderrChunks) : Buffer.concat(stderrChunks).toString(encoding);
		if (ex === null && code === 0 && signal === null) {
			cb(null, stdout, stderr);
			return;
		}
		let cmd = normalized.file;
		if (normalized.args.length > 0) cmd += ` ${normalized.args.join(" ")}`;
		if (ex === null) {
			ex = new Error(`Command failed: ${cmd}\n${stderr}`);
			ex.code = code !== null && code < 0 ? uvErrmapGet(-code)[0] : code;
			ex.killed = child.killed || killed;
			ex.signal = signal;
		}
		ex.cmd = cmd;
		cb(ex, stdout, stderr);
	};
	if (opts.timeout > 0) {
		timer = setTimeout(() => {
			timer = null;
			kill();
		}, opts.timeout);
	}
	const collect = (stream: FdReadable | null, chunks: Buffer[], name: string, isStdout: boolean) => {
		stream?.on("data", (chunk: Buffer) => {
			const total = (isStdout ? stdoutLen : stderrLen) + chunk.length;
			if (isStdout) stdoutLen = total;
			else stderrLen = total;
			if (total > opts.maxBuffer) {
				chunks.push(chunk.subarray(0, opts.maxBuffer - (total - chunk.length)));
				ex = codedError("ERR_CHILD_PROCESS_STDIO_MAXBUFFER", `${name} maxBuffer length exceeded`, RangeError);
				kill();
			} else chunks.push(chunk);
		});
	};
	collect(child.stdout, stdoutChunks, "stdout", true);
	collect(child.stderr, stderrChunks, "stderr", false);
	child.addListener("close", exithandler);
	child.addListener("error", (e: Dynamic) => {
		ex = e;
		child.stdout?.destroy();
		child.stderr?.destroy();
		exithandler(null, null);
	});
	return child;
}

/** Runs `command` in a shell, buffering its output for `callback(error, stdout, stderr)`. */
export function exec(command: string, options?: Dynamic, callback?: ExecCallback): ChildProcess {
	validateString(command, "command");
	if (typeof options === "function") {
		callback = options;
		options = undefined;
	}
	const opts: Dynamic = { ...(options ?? {}) };
	opts.shell = typeof opts.shell === "string" ? opts.shell : true;
	return execFile(command, opts, callback);
}

const promisifyCustom = SymbolFor("nodejs.util.promisify.custom");

/** `util.promisify(exec)`: resolves `{stdout, stderr}`; the error carries both too; `promise.child` is the process. */
function customPromiseExecFunction(orig: (...args: Dynamic[]) => ChildProcess): (...args: Dynamic[]) => Promise<Dynamic> {
	return (...args: Dynamic[]) => {
		const { promise, resolve, reject } = Promise.withResolvers<Dynamic>();
		(promise as Dynamic).child = orig(...args, (err: Dynamic, stdout: Dynamic, stderr: Dynamic) => {
			if (err !== null) {
				err.stdout = stdout;
				err.stderr = stderr;
				reject(err);
			} else resolve({ stdout, stderr });
		});
		return promise;
	};
}

ObjectDefineProperty(exec, promisifyCustom, { enumerable: false, value: customPromiseExecFunction(exec) });
ObjectDefineProperty(execFile, promisifyCustom, { enumerable: false, value: customPromiseExecFunction(execFile) });

// ---------------------------------------------------------------------------------------
// Synchronous spawning.
// ---------------------------------------------------------------------------------------

interface SpawnSyncResult {
	error?: Error;
	status: number | null;
	signal: string | null;
	output: (Buffer | string | null)[] | null | undefined;
	pid: number;
	stdout: Buffer | string | null | undefined;
	stderr: Buffer | string | null | undefined;
}

function syncInput(input: unknown, encoding: string | undefined): Uint8Array {
	if (typeof input === "string") return Buffer.from(input, encoding === undefined || encoding === "buffer" ? "utf8" : encoding);
	if (ArrayBuffer.isView(input)) return chunkBytes(input, undefined, "options.stdio[0]");
	throw invalidArgType("options.stdio[0]", ["Buffer", "TypedArray", "DataView", "string"], input);
}

function runSync(spec: NormalizedSpawn): SpawnSyncResult {
	const opts = spec.options;
	const maxBuffer: number = opts.maxBuffer ?? MAX_BUFFER;
	validateTimeout(opts.timeout);
	validateMaxBuffer(maxBuffer);
	const killSignal = sanitizeKillSignal(opts.killSignal);
	const encoding: string | undefined = opts.encoding == null ? undefined : opts.encoding === "buffer" ? "buffer" : normalizeEncoding(opts.encoding);
	if (encoding === undefined && opts.encoding != null) throw unknownEncoding(opts.encoding);
	const stdio = normalizeStdio(spec.stdio ?? "pipe");
	const input = opts.input != null ? syncInput(opts.input, encoding) : null;
	const plumbing = setupStdio(stdio);
	let started: number | { errno: number };
	try {
		started = launch(spec, plumbing);
	} finally {
		for (const fd of plumbing.closeAfterSpawn) closeQuietly(fd);
	}
	if (typeof started !== "number") {
		for (const fd of plumbing.parent) if (fd !== null && fd !== undefined) closeQuietly(fd);
		return {
			error: spawnError(started.errno, `spawnSync ${spec.file}`, spec.file, spec.args.slice(1)),
			status: null,
			signal: null,
			output: undefined,
			pid: 0,
			stdout: undefined,
			stderr: undefined,
		};
	}
	const pid = started;
	const chunks: Buffer[][] = plumbing.parent.map(() => []);
	const readers = new Map<number, number>();
	for (let i = 1; i < plumbing.parent.length; i++) {
		const fd = plumbing.parent[i];
		if (fd !== null && fd !== undefined) readers.set(fd, i);
	}
	let writer: number | null = plumbing.parent[0] ?? null;
	let written = 0;
	if (writer !== null && (input === null || input.length === 0)) {
		closeQuietly(writer);
		writer = null;
	}
	if (writer !== null) posix.set_blocking(writer, false);
	let failure: number | null = null;
	let total = 0;
	const deadline = opts.timeout > 0 ? Date.now() + opts.timeout : null;
	const stop = (errnoValue: number) => {
		failure = errnoValue;
		try {
			posix.kill(pid, killSignal);
		} catch (e) {
			if (!(e instanceof OSError)) throw e;
		}
		for (const fd of readers.keys()) closeQuietly(fd);
		readers.clear();
		if (writer !== null) closeQuietly(writer);
		writer = null;
	};
	while (readers.size > 0 || writer !== null) {
		let wait: number | null = null;
		if (deadline !== null) {
			wait = Math.max(0, deadline - Date.now()) / 1000;
		}
		const ready = select.select([...readers.keys()], writer === null ? [] : [writer], [], wait);
		const readable: number[] = [...ready[0]];
		const writable: number[] = [...ready[1]];
		if (readable.length === 0 && writable.length === 0 && deadline !== null && Date.now() >= deadline) {
			stop(errno.ETIMEDOUT);
			break;
		}
		for (const fd of readable) {
			const data = posix.read(fd, CHUNK);
			const index = readers.get(fd) as number;
			if (builtins.len(data) === 0) {
				closeQuietly(fd);
				readers.delete(fd);
				continue;
			}
			chunks[index].push(Buffer.from(data));
			total += builtins.len(data);
			if (total > maxBuffer) {
				stop(errno.ENOBUFS);
				break;
			}
		}
		if (failure !== null) break;
		if (writable.length > 0 && writer !== null && input !== null) {
			try {
				written += posix.write(writer, input.subarray(written));
			} catch (e) {
				if (!(e instanceof OSError)) throw e;
				if ((e as Dynamic).errno !== errno.EAGAIN) written = input.length;
			}
			if (written >= input.length) {
				closeQuietly(writer);
				writer = null;
			}
		}
	}
	// The pipes may close (or never exist, with `"ignore"`/`"inherit"`) while the child runs on:
	// the deadline still applies until it exits.
	let waitStatus: number | null = null;
	while (failure === null && deadline !== null) {
		const [reaped, statusValue] = posix.waitpid(pid, posix.WNOHANG);
		if (reaped !== 0) {
			waitStatus = statusValue;
			break;
		}
		const left = deadline - Date.now();
		if (left <= 0) {
			stop(errno.ETIMEDOUT);
			break;
		}
		select.select([], [], [], Math.min(left, EXIT_POLL_MS) / 1000);
	}
	const [status, signal] = exitStatus(waitStatus ?? posix.waitpid(pid, 0)[1]);
	const output: (Buffer | string | null)[] = plumbing.parent.map((fd, i) => {
		if (fd === null || fd === undefined || i === 0) return null;
		const bytes = Buffer.concat(chunks[i]);
		return encoding !== undefined && encoding !== "buffer" ? bytes.toString(encoding) : bytes;
	});
	const result: SpawnSyncResult = { status, signal, output, pid, stdout: output[1] ?? null, stderr: output[2] ?? null };
	if (failure !== null) {
		return { error: spawnError(failure, `spawnSync ${spec.file}`, spec.file, spec.args.slice(1)), ...result };
	}
	return result;
}

/** Runs `file` to completion: `{pid, output, stdout, stderr, status, signal, error?}`. */
export function spawnSync(file: string, args?: Dynamic, options?: Dynamic): SpawnSyncResult {
	return runSync(normalizeSpawnArguments(file, args, options));
}

/** Node's `checkExecSyncError`: the error for a failed run, carrying the result's fields. */
function checkExecSyncError(ret: SpawnSyncResult, cmd: string): Error | undefined {
	if (ret.error) return Object.assign(ret.error, ret);
	if (ret.status !== 0) {
		let msg = `Command failed: ${cmd}`;
		if (ret.stderr && ret.stderr.length > 0) msg += `\n${ret.stderr.toString()}`;
		return Object.assign(new Error(msg), ret);
	}
	return undefined;
}

/** Runs `command` in a shell to completion; returns its stdout, throws on failure. */
export function execSync(command: string, options?: Dynamic): Buffer | string {
	validateString(command, "command");
	if (options != null) validateObject(options, "options");
	const opts: Dynamic = { ...(options ?? {}) };
	opts.shell = typeof opts.shell === "string" ? opts.shell : true;
	const inheritStderr = !opts.stdio;
	const ret = runSync(normalizeSpawnArguments(command, [], opts));
	if (inheritStderr && ret.stderr) process.stderr.write(ret.stderr);
	const err = checkExecSyncError(ret, command);
	if (err) throw err;
	return ret.stdout as Buffer | string;
}

/** Runs `file` with `args` to completion; returns its stdout, throws on failure. */
export function execFileSync(file: string, args?: Dynamic, options?: Dynamic): Buffer | string {
	const normalized = normalizeExecFileArgs(file, args, options, undefined);
	const opts = normalized.options;
	const inheritStderr = !opts.stdio;
	const ret = runSync(normalizeSpawnArguments(normalized.file, normalized.args, opts));
	if (inheritStderr && ret.stderr) process.stderr.write(ret.stderr);
	const err = checkExecSyncError(ret, [opts.argv0 || normalized.file, ...normalized.args].join(" "));
	if (err) throw err;
	return ret.stdout as Buffer | string;
}

export default { ChildProcess, exec, execFile, execFileSync, execSync, spawn, spawnSync };
