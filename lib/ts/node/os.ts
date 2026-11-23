// node:os — operating-system information, backed by Python's `posix`, `pwd`, `time`
// and (for the libuv queries Python lacks) `ctypes` calls to the same system APIs
// libuv uses.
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
// Hosts: x2 runs on macOS and Linux (POSIX). `ctypes` is imported on first use by
// `uptime` (macOS), `freemem` (macOS), `cpus` (macOS) and `networkInterfaces`.
// `availableParallelism` on Linux is the scheduler affinity count; libuv also
// lowers it for a cgroup CPU quota, which is not read here.

import * as builtins from "py:builtins";
import * as errno from "py:errno";
import * as operator from "py:_operator";
import * as posix from "py:posix";
import * as pyos from "py:os";
import * as pwd from "py:pwd";
import * as signal from "py:_signal";
import * as sys from "py:sys";
import * as time from "py:time";
import { Buffer } from "node:buffer";
import { SystemError, systemErrorFrom, uvErrmapGet } from "internal:errors";
import { validateInt32 } from "internal:validators";

/** A JS or Python value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

const isMacOS = sys.platform === "darwin";
const isLinux = sys.platform.startsWith("linux");

let ctypesModule: Dynamic;
let libcHandle: Dynamic;

function ctypes(): Dynamic {
	if (ctypesModule === undefined) ctypesModule = builtins.__import__("ctypes");
	return ctypesModule;
}

function libc(): Dynamic {
	if (libcHandle === undefined) libcHandle = ctypes().CDLL(null, ctypes().DEFAULT_MODE, null, true);
	return libcHandle;
}

/** `ctypes.<type> * n` (an array type). */
function arrayType(type: Dynamic, n: number): Dynamic {
	return operator.mul(type, n);
}

function cString(text: string): Dynamic {
	return builtins.str.encode(text, "utf-8");
}

/** macOS `sysctlbyname` for a fixed-size scalar `type`; `undefined` when the name is unknown. */
function sysctlScalar(name: string, type: Dynamic): number | undefined {
	const c = ctypes();
	const value = type();
	const size = c.c_size_t(c.sizeof(value));
	if (libc().sysctlbyname(cString(name), c.byref(value), c.byref(size), null, 0) !== 0) return undefined;
	return value.value;
}

/** macOS `sysctlbyname` for a string value. */
function sysctlString(name: string): string | undefined {
	const c = ctypes();
	const size = c.c_size_t(0);
	if (libc().sysctlbyname(cString(name), null, c.byref(size), null, 0) !== 0) return undefined;
	const buffer = c.create_string_buffer(size.value);
	if (libc().sysctlbyname(cString(name), buffer, c.byref(size), null, 0) !== 0) return undefined;
	return buffer.value.decode("utf-8", "replace");
}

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

/** `$HOME` when set and non-empty, else the passwd entry of the effective user (libuv `uv_os_homedir`). */
export function homedir(): string {
	const home = pyos.environ.get("HOME");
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
		const value = pyos.environ.get(name);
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
		const c = ctypes();
		const timeval = arrayType(c.c_long, 2)();
		const size = c.c_size_t(c.sizeof(timeval));
		if (libc().sysctlbyname(cString("kern.boottime"), timeval, c.byref(size), null, 0) !== 0) {
			throwSystemError(errno.errorcode[c.get_errno()] ?? "EINVAL", "uv_uptime");
		}
		return Math.floor(time.time()) - timeval[0];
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
		const c = ctypes();
		const lib = libc();
		lib.mach_host_self.restype = c.c_uint;
		lib.host_statistics.argtypes = builtins.tuple([c.c_uint, c.c_int, c.c_void_p, c.c_void_p]);
		const HOST_VM_INFO = 2;
		const HOST_VM_INFO_COUNT = 15;
		const info = arrayType(c.c_int, HOST_VM_INFO_COUNT)();
		const count = c.c_uint(HOST_VM_INFO_COUNT);
		if (lib.host_statistics(lib.mach_host_self(), HOST_VM_INFO, info, c.byref(count)) !== 0) return 0;
		return (info[0] >>> 0) * posix.sysconf("SC_PAGESIZE");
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

/** CPU speed on Apple silicon, where `hw.cpufrequency` is absent: `hw.tbfrequency * kern.clockrate.hz` (as libuv). */
function timebaseCpuSpeed(): number {
	const c = ctypes();
	const tbfrequency = sysctlScalar("hw.tbfrequency", c.c_uint64) ?? 0;
	const clockinfo = arrayType(c.c_int, 5)();
	const size = c.c_size_t(c.sizeof(clockinfo));
	if (libc().sysctlbyname(cString("kern.clockrate"), clockinfo, c.byref(size), null, 0) !== 0) return 0;
	return tbfrequency * clockinfo[0];
}

function darwinCpus(): CpuInfo[] {
	const c = ctypes();
	const lib = libc();
	const multiplier = Math.floor(1000 / posix.sysconf("SC_CLK_TCK"));
	const model = sysctlString("machdep.cpu.brand_string") ?? "";
	let cpuspeed = sysctlScalar("hw.cpufrequency", c.c_uint64);
	if (cpuspeed === undefined) cpuspeed = timebaseCpuSpeed();
	lib.mach_host_self.restype = c.c_uint;
	lib.host_processor_info.argtypes = builtins.tuple([c.c_uint, c.c_int, c.c_void_p, c.c_void_p, c.c_void_p]);
	lib.vm_deallocate.argtypes = builtins.tuple([c.c_uint, c.c_void_p, c.c_size_t]);
	const PROCESSOR_CPU_LOAD_INFO = 2;
	const CPU_STATE_MAX = 4;
	const numcpus = c.c_uint(0);
	const info = c.c_void_p(0);
	const msgType = c.c_uint(0);
	if (lib.host_processor_info(lib.mach_host_self(), PROCESSOR_CPU_LOAD_INFO, c.byref(numcpus), c.byref(info), c.byref(msgType)) !== 0) {
		throwSystemError("EINVAL", "uv_cpu_info");
	}
	const ticks = c.cast(info, c.POINTER(c.c_uint));
	const result: CpuInfo[] = [];
	for (let i = 0; i < numcpus.value; i++) {
		const base = i * CPU_STATE_MAX;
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
	const taskSelf = c.c_uint.in_dll(lib, "mach_task_self_").value;
	lib.vm_deallocate(taskSelf, info, msgType.value * c.sizeof(c.c_int));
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
	const c = ctypes();
	const lib = libc();
	const socketModule = builtins.__import__("_socket");
	const AF_INET = socketModule.AF_INET;
	const AF_INET6 = socketModule.AF_INET6;
	const AF_LINK = isMacOS ? 18 : 17;
	const IFF_UP = 0x1;
	const IFF_LOOPBACK = 0x8;
	const IFF_RUNNING = 0x40;
	const P = c.sizeof(c.c_void_p);
	lib.getifaddrs.argtypes = builtins.tuple([c.c_void_p]);
	lib.freeifaddrs.argtypes = builtins.tuple([c.c_void_p]);
	const head = c.c_void_p(0);
	if (lib.getifaddrs(c.byref(head)) !== 0) {
		const code = errno.errorcode[c.get_errno()] ?? "EINVAL";
		throwSystemError(code, "uv_interface_addresses");
	}
	const pointerAt = (addr: number): number => c.c_void_p.from_address(addr).value ?? 0;
	const familyOf = (sa: number): number => (isMacOS ? c.c_uint8.from_address(sa + 1).value : c.c_uint16.from_address(sa).value);
	interface Raw {
		name: string;
		flags: number;
		addr: number;
		netmask: number;
	}
	const raws: Raw[] = [];
	try {
		for (let ent = head.value ?? 0; ent !== 0; ent = pointerAt(ent)) {
			raws.push({
				name: String(c.string_at(pointerAt(ent + P)).decode("utf-8", "replace")),
				flags: c.c_uint.from_address(ent + 2 * P).value,
				addr: pointerAt(ent + 3 * P),
				netmask: pointerAt(ent + 4 * P),
			});
		}
		const macs: { [name: string]: string } = Object.create(null);
		for (const r of raws) {
			if (r.addr === 0 || familyOf(r.addr) !== AF_LINK) continue;
			let bytes: Dynamic;
			if (isMacOS) {
				const nlen = c.c_uint8.from_address(r.addr + 5).value;
				const alen = c.c_uint8.from_address(r.addr + 6).value;
				bytes = alen >= 6 ? c.string_at(r.addr + 8 + nlen, 6) : builtins.bytes(6);
			} else {
				bytes = c.string_at(r.addr + 12, 6);
			}
			const parts: string[] = [];
			for (let i = 0; i < 6; i++) parts.push(bytes[i].toString(16).padStart(2, "0"));
			if (!(r.name in macs)) macs[r.name] = parts.join(":");
		}
		const result: { [name: string]: NetworkInterfaceInfo[] } = {};
		for (const r of raws) {
			if ((r.flags & IFF_UP) === 0 || (r.flags & IFF_RUNNING) === 0 || r.addr === 0) continue;
			const family = familyOf(r.addr);
			if (family !== AF_INET && family !== AF_INET6) continue;
			const v6 = family === AF_INET6;
			const address = String(socketModule.inet_ntop(family, c.string_at(r.addr + (v6 ? 8 : 4), v6 ? 16 : 4)));
			const netmask = r.netmask === 0
				? (v6 ? "::" : "0.0.0.0")
				: String(socketModule.inet_ntop(family, c.string_at(r.netmask + (v6 ? 8 : 4), v6 ? 16 : 4)));
			const familyName = v6 ? "IPv6" : "IPv4";
			const entry: NetworkInterfaceInfo = {
				address,
				netmask,
				family: familyName,
				mac: macs[r.name] ?? "00:00:00:00:00:00",
				internal: (r.flags & IFF_LOOPBACK) !== 0,
				cidr: getCIDR(address, netmask, familyName),
			};
			if (v6) entry.scopeid = c.c_uint32.from_address(r.addr + 24).value;
			const existing = result[r.name];
			if (existing !== undefined) existing.push(entry);
			else result[r.name] = [entry];
		}
		return result;
	} finally {
		lib.freeifaddrs(head);
	}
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
	const asBuffer = options?.encoding === "buffer";
	const text = (s: string): Dynamic => (asBuffer ? Buffer.from(s) : s);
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
	const out: { [name: string]: number } = Object.create(null);
	for (const name of names) {
		if (builtins.hasattr(module, name)) out[name] = builtins.int(builtins.getattr(module, name));
	}
	return out;
}

/** `os.constants`: errno and signal numbers of this platform, priority levels, dlopen flags. */
export const constants = {
	UV_UDP_REUSEADDR: 4,
	dlopen: pickDefined(posix, ["RTLD_LAZY", "RTLD_NOW", "RTLD_GLOBAL", "RTLD_LOCAL", "RTLD_DEEPBIND"]),
	errno: pickDefined(errno, errnoNames),
	signals: Object.freeze(pickDefined(signal, signalNames)),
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
