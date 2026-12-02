// node:os — operating-system information, backed by Python's `posix`, `pwd`, `time`
// and (for the libuv queries Python lacks) natives over the same system APIs libuv
// uses (`internal:node/os`).
//
// API shapes, constants and error conventions follow Node.js lib/os.js and
// src/node_os.cc / src/node_constants.cc; the system queries mirror libuv
// (src/unix/darwin.c, linux.c, core.c, bsd-ifaddrs.c).
//
// Copyright Joyent, Inc. and other Node contributors.
//
// Permission is hereby granted, free of charge, to any person obtaining a
// copy of this software and associated documentation files (the
// "Software"), to deal in the Software without restriction, including
// without limitation the rights to use, copy, modify, merge, publish,
// distribute, sublicense, and/or sell copies of the Software, and to permit
// persons to whom the Software is furnished to do so, subject to the
// following conditions:
//
// The above copyright notice and this permission notice shall be included
// in all copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS
// OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF
// MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN
// NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM,
// DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR
// OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE
// USE OR OTHER DEALINGS IN THE SOFTWARE.
//
// Hosts: x2 runs on macOS and Linux (POSIX). The natives serve `uptime` (macOS),
// `freemem` (macOS), `cpus` (macOS) and `networkInterfaces`; no Python package is imported,
// so a JS program using `node:os` does not run Python's deferred `site`.
// `availableParallelism` on Linux is the scheduler affinity count; libuv also
// lowers it for a cgroup CPU quota, which is not read here.

import * as builtins from "py:builtins";
import * as errno from "py:errno";
import * as posix from "py:posix";
import * as pwd from "py:pwd";
import * as signal from "py:_signal";
import * as sys from "py:sys";
import * as time from "py:time";
import { SystemError, systemErrorFrom, uvErrmapGet } from "internal:errors";
import * as modules from "internal:modules";
import { validateInt32 } from "internal:validators";
import * as natives from "internal:node/os";
import { ObjectCreate, ObjectFreeze, StringPrototypeStartsWith } from "internal:primordials";

/** A JS or Python value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

const isMacOS = sys.platform === "darwin";
const isLinux = StringPrototypeStartsWith(sys.platform, "linux");

/** Reads a whole text file through Python's `open`; `undefined` when it cannot be read. */
function readTextFile(path: string): string | undefined {
	try {
		const file = builtins.open(path, "r", -1, "utf-8", "replace");
		try {
			return file.read();
		} finally {
			file.close();
		}
	} catch {
		return undefined;
	}
}

/** `/proc/meminfo` value of `field` in bytes. */
function procMeminfo(field: string): number | undefined {
	const text = readTextFile("/proc/meminfo");
	if (text === undefined) return undefined;
	for (const line of text.split("\n")) {
		if (line.startsWith(`${field}:`)) {
			const kib = Number.parseInt(line.slice(field.length + 1).trim(), 10);
			if (Number.isFinite(kib)) return kib * 1024;
		}
	}
	return undefined;
}

function throwSystemError(code: string, syscall: string): never {
	const errnoValue: number = errno[code];
	const [name, message] = uvErrmapGet(errnoValue);
	throw new SystemError({ errno: -errnoValue, code: name, message, syscall });
}

export const EOL = "\n";
export const devNull = "/dev/null";

/** `process.arch` naming of the machine: x64, arm64, ia32, arm, ppc64, s390x, riscv64, loong64, mips… */
export function arch(): string {
	const machine = String(posix.uname().machine);
	switch (machine) {
		case "x86_64":
		case "amd64":
			return "x64";
		case "aarch64":
		case "arm64":
			return "arm64";
		case "i386":
		case "i486":
		case "i586":
		case "i686":
		case "x86":
			return "ia32";
		case "ppc64le":
		case "ppc64":
			return "ppc64";
		case "ppc":
			return "ppc";
		case "s390x":
			return "s390x";
		case "s390":
			return "s390";
		case "riscv64":
			return "riscv64";
		case "loongarch64":
			return "loong64";
		case "mips64":
			return "mips64el";
		case "mips":
			return "mipsel";
		default:
			return machine.startsWith("arm") ? "arm" : machine;
	}
}

/** `process.platform`: `sys.platform` without a trailing version (`freebsd14` → `freebsd`, `sunos5` → `sunos`). */
export function platform(): string {
	return sys.platform.replace(/\d+$/, "");
}

export function type(): string {
	return String(posix.uname().sysname);
}

export function release(): string {
	return String(posix.uname().release);
}

export function version(): string {
	return String(posix.uname().version);
}

export function machine(): string {
	return String(posix.uname().machine);
}

export function hostname(): string {
	return String(posix.uname().nodename);
}

export function endianness(): string {
	return sys.byteorder === "little" ? "LE" : "BE";
}

/**
 * `os.environ.get(name)`: Python's mapping once `os` is loaded (a Python program may have
 * changed it), else the process environment it would copy, decoded as it would be. Importing
 * `os` costs a process about a millisecond and a third of a megabyte of live heap, which a
 * program reading `homedir()` or `tmpdir()` at start-up need not pay.
 */
function environmentVariable(name: string): Dynamic {
	const os = builtins.dict.get(sys.modules, "os");
	if (os != null) return os.environ.get(name);
	const encoding: string = sys.getfilesystemencoding();
	const value = builtins.dict.get(posix.environ, builtins.str.encode(name, encoding, "surrogateescape"));
	return value == null ? value : value.decode(encoding, "surrogateescape");
}

/** `$HOME` when set and non-empty, else the passwd entry of the effective user (libuv `uv_os_homedir`). */
export function homedir(): string {
	const home = environmentVariable("HOME");
	if (typeof home === "string" && home.length > 0) return home;
	try {
		return String(pwd.getpwuid(posix.geteuid()).pw_dir);
	} catch (e) {
		if (builtins.isinstance(e, builtins.KeyError)) throwSystemError("ENOENT", "uv_os_homedir");
		throw systemErrorFrom(e, "uv_os_homedir");
	}
}

/** libuv `uv_os_tmpdir`: TMPDIR, TMP, TEMP or TEMPDIR (first non-empty), else `/tmp`; trailing `/` removed. */
export function tmpdir(): string {
	let path = "/tmp";
	for (const name of ["TMPDIR", "TMP", "TEMP", "TEMPDIR"]) {
		const value = environmentVariable(name);
		if (typeof value === "string" && value.length > 0) {
			path = value;
			break;
		}
	}
	if (path.length > 1 && path.endsWith("/")) path = path.slice(0, -1);
	return path;
}

/** Seconds since boot: `now - kern.boottime` on macOS; `/proc/uptime` (or CLOCK_BOOTTIME) on Linux. */
export function uptime(): number {
	if (isMacOS) {
		const boot: number = natives.bootTime();
		if (boot < 0) throwSystemError(errno.errorcode[-boot] ?? "EINVAL", "uv_uptime");
		return Math.floor(time.time()) - boot;
	}
	const text = readTextFile("/proc/uptime");
	if (text !== undefined) {
		const value = Number.parseFloat(text);
		if (Number.isFinite(value)) return value;
	}
	return Math.floor(time.clock_gettime(time.CLOCK_BOOTTIME));
}

/** `[1, 5, 15]`-minute load averages. */
export function loadavg(): number[] {
	const avg = posix.getloadavg();
	return [avg[0], avg[1], avg[2]];
}

/** Total physical memory in bytes. */
export function totalmem(): number {
	if (isLinux) {
		const total = procMeminfo("MemTotal");
		if (total !== undefined) return total;
	}
	return posix.sysconf("SC_PHYS_PAGES") * posix.sysconf("SC_PAGE_SIZE");
}

/** Free memory in bytes: `host_statistics` free pages on macOS, `MemAvailable` on Linux. */
export function freemem(): number {
	if (isMacOS) {
		const pages: number = natives.freePages();
		if (pages < 0) return 0;
		return pages * posix.sysconf("SC_PAGESIZE");
	}
	const available = procMeminfo("MemAvailable");
	if (available !== undefined) return available;
	return posix.sysconf("SC_AVPHYS_PAGES") * posix.sysconf("SC_PAGE_SIZE");
}

/** Logical CPUs the process may run on. */
export function availableParallelism(): number {
	if (typeof posix.sched_getaffinity === "function") {
		const n = builtins.len(posix.sched_getaffinity(0));
		if (n > 0) return n;
	}
	const count = posix.cpu_count();
	return count === null || count < 1 ? 1 : count;
}

interface CpuInfo {
	model: string;
	speed: number;
	times: { user: number; nice: number; sys: number; idle: number; irq: number };
}

function darwinCpus(): CpuInfo[] {
	const multiplier = Math.floor(1000 / posix.sysconf("SC_CLK_TCK"));
	// `[model, speed (Hz: hw.cpufrequency, else hw.tbfrequency * kern.clockrate.hz as libuv
	// computes it on Apple silicon), user/system/idle/nice ticks per CPU]`.
	const info: [string, number, number[]] | null = natives.cpuInfo();
	if (info === null) throwSystemError("EINVAL", "uv_cpu_info");
	const [model, cpuspeed, ticks] = info;
	const CPU_STATE_MAX = 4;
	const result: CpuInfo[] = [];
	for (let base = 0; base + CPU_STATE_MAX <= ticks.length; base += CPU_STATE_MAX) {
		result.push({
			model,
			speed: Math.floor(cpuspeed / 1000000),
			times: {
				user: ticks[base] * multiplier,
				nice: ticks[base + 3] * multiplier,
				sys: ticks[base + 1] * multiplier,
				idle: ticks[base + 2] * multiplier,
				irq: 0,
			},
		});
	}
	return result;
}

function linuxCpus(): CpuInfo[] {
	const multiplier = Math.floor(1000 / posix.sysconf("SC_CLK_TCK"));
	const stat = readTextFile("/proc/stat");
	if (stat === undefined) throwSystemError("ENOENT", "uv_cpu_info");
	const entries: { cpu: number; t: number[] }[] = [];
	for (const line of stat.split("\n").slice(1)) {
		const m = /^cpu(\d+) (\d+) (\d+) (\d+) (\d+) (\d+) (\d+)/.exec(line);
		if (m === null) break;
		entries.push({ cpu: Number(m[1]), t: [Number(m[2]), Number(m[3]), Number(m[4]), Number(m[5]), Number(m[7])] });
	}
	const models: string[] = [];
	const cpuinfo = readTextFile("/proc/cpuinfo") ?? "";
	for (const line of cpuinfo.split("\n")) {
		if (line.startsWith("model name\t: ")) models.push(line.slice("model name\t: ".length));
	}
	return entries.map((entry, i) => {
		const freqText = readTextFile(`/sys/devices/system/cpu/cpu${entry.cpu}/cpufreq/scaling_cur_freq`);
		const freq = freqText === undefined ? 0 : Number.parseInt(freqText, 10) || 0;
		return {
			model: models[i] ?? "unknown",
			speed: Math.floor(freq / 1000),
			times: {
				user: entry.t[0] * multiplier,
				nice: entry.t[1] * multiplier,
				sys: entry.t[2] * multiplier,
				idle: entry.t[3] * multiplier,
				irq: entry.t[4] * multiplier,
			},
		};
	});
}

/** One entry per logical CPU: `{model, speed (MHz), times: {user, nice, sys, idle, irq} (ms)}`. */
export function cpus(): CpuInfo[] {
	return isMacOS ? darwinCpus() : linuxCpus();
}

interface NetworkInterfaceInfo {
	address: string;
	netmask: string;
	family: string;
	mac: string;
	internal: boolean;
	cidr: string | null;
	scopeid?: number;
}

/** Node's `getCIDR`: `address/prefix`, or null when the netmask is not contiguous. */
function getCIDR(address: string, netmask: string, family: string): string | null {
	let ones = 0;
	let split = ".";
	let range = 10;
	let groupLength = 8;
	let hasZeros = false;
	let lastPos = 0;
	if (family === "IPv6") {
		split = ":";
		range = 16;
		groupLength = 16;
	}
	for (let i = 0; i < netmask.length; i++) {
		if (netmask[i] !== split) {
			if (i + 1 < netmask.length) continue;
			i++;
		}
		const part = netmask.slice(lastPos, i);
		lastPos = i + 1;
		if (part !== "") {
			if (hasZeros) {
				if (part !== "0") return null;
			} else {
				const binary = Number.parseInt(part, range).toString(2);
				const binaryOnes = binary.replace(/0+$/, "").length;
				if (binaryOnes !== 0 && binary.slice(0, binaryOnes).indexOf("0") !== -1) return null;
				ones += binaryOnes;
				if (binaryOnes !== groupLength) {
					if (binary.slice(binaryOnes).indexOf("1") !== -1) return null;
					hasZeros = true;
				}
			}
		}
	}
	return `${address}/${ones}`;
}

/** Network interfaces with assigned addresses (libuv `uv_interface_addresses` over `getifaddrs`). */
export function networkInterfaces(): { [name: string]: NetworkInterfaceInfo[] } {
	const IFF_UP = 0x1;
	const IFF_LOOPBACK = 0x8;
	const IFF_RUNNING = 0x40;
	// `[links, addresses]` in `getifaddrs` order: `[name, mac]` per link-layer entry and
	// `[name, flags, isIPv6, address, netmask | null, scopeid]` per IPv4/IPv6 address, or
	// `-errno`.
	const raw: [[string, string][], [string, number, boolean, string, string | null, number][]] | number =
		natives.interfaces();
	if (typeof raw === "number") throwSystemError(errno.errorcode[-raw] ?? "EINVAL", "uv_interface_addresses");
	const [links, addresses] = raw;
	const macs: { [name: string]: string } = Object.create(null);
	for (const [name, mac] of links) {
		if (!(name in macs)) macs[name] = mac;
	}
	const result: { [name: string]: NetworkInterfaceInfo[] } = {};
	for (const [name, flags, v6, address, mask, scopeid] of addresses) {
		if ((flags & IFF_UP) === 0 || (flags & IFF_RUNNING) === 0) continue;
		const netmask = mask ?? (v6 ? "::" : "0.0.0.0");
		const familyName = v6 ? "IPv6" : "IPv4";
		const entry: NetworkInterfaceInfo = {
			address,
			netmask,
			family: familyName,
			mac: macs[name] ?? "00:00:00:00:00:00",
			internal: (flags & IFF_LOOPBACK) !== 0,
			cidr: getCIDR(address, netmask, familyName),
		};
		if (v6) entry.scopeid = scopeid;
		const existing = result[name];
		if (existing !== undefined) existing.push(entry);
		else result[name] = [entry];
	}
	return result;
}

/** Scheduling priority of `pid` (default: this process). */
export function getPriority(pid?: number): number {
	if (pid === undefined) pid = 0;
	else validateInt32(pid, "pid");
	try {
		return posix.getpriority(posix.PRIO_PROCESS, pid);
	} catch (e) {
		throw systemErrorFrom(e, "uv_os_getpriority");
	}
}

/** Sets the scheduling priority of `pid` (`setPriority(priority)` targets this process). */
export function setPriority(pid: number, priority?: number): void {
	if (priority === undefined) {
		priority = pid;
		pid = 0;
	}
	validateInt32(pid, "pid");
	validateInt32(priority, "priority", -20, 19);
	try {
		posix.setpriority(posix.PRIO_PROCESS, pid, priority);
	} catch (e) {
		throw systemErrorFrom(e, "uv_os_setpriority");
	}
}

/** The passwd entry of the effective user; `{encoding: "buffer"}` returns Buffers for the strings. */
export function userInfo(options?: { encoding?: string }): Dynamic {
	if (typeof options !== "object") options = undefined;
	let entry: Dynamic;
	try {
		entry = pwd.getpwuid(posix.geteuid());
	} catch (e) {
		if (builtins.isinstance(e, builtins.KeyError)) throwSystemError("ENOENT", "uv_os_get_passwd");
		throw systemErrorFrom(e, "uv_os_get_passwd");
	}
	// (`node:buffer` loads here only: with the web streams it brings, it costs every program and
	// worker that requires `node:os` a millisecond.)
	const Buffer = options?.encoding === "buffer" ? modules.builtin("node:buffer").Buffer : undefined;
	const text = (s: string): Dynamic => (Buffer ? Buffer.from(s) : s);
	return {
		uid: entry.pw_uid,
		gid: entry.pw_gid,
		username: text(String(entry.pw_name)),
		homedir: text(String(entry.pw_dir)),
		shell: entry.pw_shell ? text(String(entry.pw_shell)) : null,
	};
}

const errnoNames = [
	"E2BIG", "EACCES", "EADDRINUSE", "EADDRNOTAVAIL", "EAFNOSUPPORT", "EAGAIN", "EALREADY", "EBADF", "EBADMSG", "EBUSY",
	"ECANCELED", "ECHILD", "ECONNABORTED", "ECONNREFUSED", "ECONNRESET", "EDEADLK", "EDESTADDRREQ", "EDOM", "EDQUOT", "EEXIST",
	"EFAULT", "EFBIG", "EHOSTUNREACH", "EIDRM", "EILSEQ", "EINPROGRESS", "EINTR", "EINVAL", "EIO", "EISCONN",
	"EISDIR", "ELOOP", "EMFILE", "EMLINK", "EMSGSIZE", "EMULTIHOP", "ENAMETOOLONG", "ENETDOWN", "ENETRESET", "ENETUNREACH",
	"ENFILE", "ENOBUFS", "ENODATA", "ENODEV", "ENOENT", "ENOEXEC", "ENOLCK", "ENOLINK", "ENOMEM", "ENOMSG",
	"ENOPROTOOPT", "ENOSPC", "ENOSR", "ENOSTR", "ENOSYS", "ENOTCONN", "ENOTDIR", "ENOTEMPTY", "ENOTSOCK", "ENOTSUP",
	"ENOTTY", "ENXIO", "EOPNOTSUPP", "EOVERFLOW", "EPERM", "EPIPE", "EPROTO", "EPROTONOSUPPORT", "EPROTOTYPE", "ERANGE",
	"EROFS", "ESPIPE", "ESRCH", "ESTALE", "ETIME", "ETIMEDOUT", "ETXTBSY", "EWOULDBLOCK", "EXDEV",
];

const signalNames = [
	"SIGHUP", "SIGINT", "SIGQUIT", "SIGILL", "SIGTRAP", "SIGABRT", "SIGIOT", "SIGBUS", "SIGFPE", "SIGKILL",
	"SIGUSR1", "SIGSEGV", "SIGUSR2", "SIGPIPE", "SIGALRM", "SIGTERM", "SIGCHLD", "SIGSTKFLT", "SIGCONT", "SIGSTOP",
	"SIGTSTP", "SIGBREAK", "SIGTTIN", "SIGTTOU", "SIGURG", "SIGXCPU", "SIGXFSZ", "SIGVTALRM", "SIGPROF", "SIGWINCH",
	"SIGIO", "SIGPOLL", "SIGLOST", "SIGPWR", "SIGINFO", "SIGSYS", "SIGUNUSED",
];

function pickDefined(module: Dynamic, names: string[]): { [name: string]: number } {
	const out: { [name: string]: number } = ObjectCreate(null);
	for (let index = 0; index < names.length; index++) {
		const name = names[index];
		if (builtins.hasattr(module, name)) out[name] = builtins.int(builtins.getattr(module, name));
	}
	return out;
}

/** `os.constants`: errno and signal numbers of this platform, priority levels, dlopen flags. */
export const constants = {
	UV_UDP_REUSEADDR: 4,
	dlopen: pickDefined(posix, ["RTLD_LAZY", "RTLD_NOW", "RTLD_GLOBAL", "RTLD_LOCAL", "RTLD_DEEPBIND"]),
	errno: pickDefined(errno, errnoNames),
	signals: ObjectFreeze(pickDefined(signal, signalNames)),
	priority: {
		PRIORITY_LOW: 19,
		PRIORITY_BELOW_NORMAL: 10,
		PRIORITY_NORMAL: 0,
		PRIORITY_ABOVE_NORMAL: -7,
		PRIORITY_HIGH: -14,
		PRIORITY_HIGHEST: -20,
	},
};

export default {
	arch,
	availableParallelism,
	cpus,
	endianness,
	freemem,
	getPriority,
	homedir,
	hostname,
	loadavg,
	networkInterfaces,
	platform,
	release,
	setPriority,
	tmpdir,
	totalmem,
	type,
	userInfo,
	uptime,
	version,
	machine,
	constants,
	EOL,
	devNull,
};
