// Oracle: bun and x2 print identical stdout for this file.
import { spawnSync } from "bun";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

/** `process` with its members typed loosely, to call them with arguments their types reject. */
const proc: Record<string, Function> & typeof process = process as never;

/** Runs `run` and prints "ok" or its error's name, code, message, errno, syscall and path (Bun's credential setters return 0, Node's undefined; the result is not printed). */
const show = (label: string, run: () => unknown) => {
	try {
		run();
		console.log(label, "ok");
	} catch (error) {
		if (!(error instanceof Error)) throw error;
		console.log(
			label,
			"throws",
			error.name,
			"code" in error ? error.code : undefined,
			JSON.stringify(error.message),
			"errno" in error ? error.errno : undefined,
			"syscall" in error ? error.syscall : undefined,
			"path" in error ? error.path : undefined,
		);
	}
};

// Every member's type, and each function's length.
const members = [
	"version", "versions", "release", "revision", "isBun", "browser", "title", "debugPort", "reallyExit",
	"connected", "send", "disconnect", "channel", "getgroups", "setgroups", "initgroups", "setuid", "setgid",
	"seteuid", "setegid", "execve", "availableMemory", "constrainedMemory", "resourceUsage", "threadCpuUsage",
	"getActiveResourcesInfo", "getBuiltinModule", "binding", "assert", "hasUncaughtExceptionCaptureCallback",
	"setUncaughtExceptionCaptureCallback", "setSourceMapsEnabled", "ref", "unref", "loadEnvFile",
	"allowedNodeEnvironmentFlags", "report", "finalization", "moduleLoadList", "openStdin",
];
for (const name of members) {
	const value: unknown = proc[name];
	console.log(name, name in process, typeof value, typeof value === "function" ? value.length : "");
}

// Fixed values.
console.log("version", process.version, process.versions.node, process.versions.bun === Bun.version, process.versions.bun);
console.log("versions keep icu", typeof process.versions.icu, typeof process.versions.unicode);
const release = process.release;
const arch = { x64: "x64", arm64: "aarch64" }[process.arch] ?? process.arch;
const os = process.platform === "win32" ? "windows" : process.platform;
console.log("release", JSON.stringify(Object.keys(release)), release.name, release.headersUrl);
console.log("release source", release.sourceUrl.replace(`bun-${os}-${arch}`, "bun-OS-ARCH"));
console.log("revision", process.revision === Bun.revision, process.revision);
console.log("isBun", process.isBun, "browser", proc.browser, "debugPort", process.debugPort, "connected", process.connected);
console.log("ipc absent", process.send, process.disconnect, process.channel);
console.log("title", typeof process.title);
process.title = "x2-test-title";
console.log("title set", process.title);
console.log("moduleLoadList", JSON.stringify(proc.moduleLoadList), "active", JSON.stringify(process.getActiveResourcesInfo()));
console.log("binding", typeof proc.binding("fs"), "sourceMaps", proc.setSourceMapsEnabled(true));

// The credential calls: ids, names and their errors.
const groups = process.getgroups();
console.log("getgroups", Array.isArray(groups), typeof groups[0], groups.includes(process.getegid()));
show("setuid self", () => process.setuid(process.getuid()));
show("setgid self", () => process.setgid(process.getgid()));
show("seteuid self", () => process.seteuid(process.geteuid()));
show("setegid self", () => process.setegid(process.getegid()));
show("setuid object", () => proc.setuid({}));
show("setuid negative", () => process.setuid(-1));
show("setuid fraction", () => process.setuid(1.5));
show("setuid unknown", () => process.setuid("no-such-user-x2"));
show("setgid unknown", () => process.setgid("no-such-group-x2"));
show("seteuid unknown", () => process.seteuid("no-such-user-x2"));
show("setegid unknown", () => process.setegid("no-such-group-x2"));
show("setgroups number", () => proc.setgroups(1));
show("setgroups object", () => proc.setgroups([{}]));
show("setgroups negative", () => process.setgroups([-1]));
show("setgroups unknown", () => process.setgroups([0, "no-such-group-x2"]));
try {
	process.setgroups([process.getegid()]);
	console.log("setgroups self ok");
} catch (error) {
	// Bun names the failing call setgid; only the code is compared.
	console.log("setgroups self", error instanceof Error && "code" in error ? error.code : error);
}
show("initgroups user object", () => proc.initgroups({}, 0));
show("initgroups group object", () => proc.initgroups(0, {}));
show("initgroups user negative", () => process.initgroups(-1, 0));
show("initgroups uid unknown", () => process.initgroups(2147483000, 0));
show("initgroups group unknown", () => process.initgroups(process.getuid(), "no-such-group-x2"));
if (process.getuid() !== 0) show("setuid root", () => process.setuid(0));

// execve validates before replacing the process.
show("execve path", () => proc.execve(1));
show("execve args", () => proc.execve("/bin/true", 1));
show("execve arg", () => proc.execve("/bin/true", [1]));
show("execve nul", () => process.execve("/bin/true", ["a\0"]));
show("execve env", () => proc.execve("/bin/true", [], 1));
show("execve env value", () => proc.execve("/bin/true", [], { A: 1 }));

// Memory and CPU usage.
console.log("availableMemory", typeof process.availableMemory(), process.availableMemory() > 0);
console.log("constrainedMemory", typeof process.constrainedMemory());
const usage = process.resourceUsage();
console.log("resourceUsage", JSON.stringify(Object.keys(usage)), Object.values(usage).every((n) => typeof n === "number"));
const cpu = process.threadCpuUsage();
console.log("threadCpuUsage", JSON.stringify(Object.keys(cpu)), typeof cpu.user, typeof cpu.system);
const since = process.threadCpuUsage(cpu);
console.log("threadCpuUsage since", since.user >= 0, since.system >= 0);
show("threadCpuUsage number", () => proc.threadCpuUsage(1));

// Builtin modules.
const builtin = (id: string) => process.getBuiltinModule(id);
console.log(
	"getBuiltinModule",
	builtin("fs") === require("fs"),
	builtin("node:fs") === require("fs"),
	builtin("node:path") === require("path"),
	builtin("fs/promises") === require("fs/promises"),
	builtin("bun") === Bun,
	builtin("no-such-module"),
	builtin("test"),
	builtin("node:no-such-module"),
);
show("getBuiltinModule number", () => proc.getBuiltinModule(1));

// assert, ref/unref.
show("assert true", () => proc.assert(1));
show("assert message", () => proc.assert(0, "boom"));
show("assert default", () => proc.assert(0));
const refable = { ref: () => console.log("ref called"), unref: () => console.log("unref called") };
console.log("ref", proc.ref(refable), proc.unref(refable), proc.ref(null), proc.unref(1));

// allowedNodeEnvironmentFlags, report, finalization.
const flags = process.allowedNodeEnvironmentFlags;
console.log("flags", flags instanceof Set, flags.size, flags.has("--require"), flags.has("--max-old-space-size"));
console.log("flags list", JSON.stringify([...flags]));
const report = proc.report;
console.log("report", JSON.stringify(Object.keys(report)), typeof report.getReport, typeof report.writeReport);
const full = report.getReport();
console.log("report keys", JSON.stringify(Object.keys(full)));
const header = full.header;
console.log("report header", JSON.stringify(Object.keys(header)));
console.log("report header values", header.reportVersion, header.event, header.trigger, header.nodejsVersion, header.processId === process.pid);
const finalization = proc.finalization;
console.log("finalization", JSON.stringify(Object.keys(finalization)), finalization.register.length, finalization.registerBeforeExit.length, finalization.unregister.length);
show("finalization number", () => finalization.register(1, () => {}));
show("finalization null", () => finalization.unregister(null));

const dir = mkdtempSync(join(tmpdir(), "x2-process-members-"));

/** Runs `source` as a script of its own and prints its exit code and stdout. */
const runScript = (label: string, source: string) => {
	const script = join(dir, `${label}.js`);
	writeFileSync(script, source);
	const child = spawnSync([process.execPath, script]);
	console.log(label, child.exitCode, JSON.stringify(child.stdout.toString()));
};

// Finalization callbacks run on beforeExit and exit for live objects. A child of its own,
// since Bun skips them once a process has a capture callback, which this one sets below.
runScript(
	"finalization-run",
	`const kept = { name: "kept" };
const dropped = { name: "dropped" };
const report = (obj, event) => console.log("finalize", obj.name, event);
process.finalization.register(kept, report);
process.finalization.registerBeforeExit(kept, report);
process.finalization.register(dropped, report);
process.finalization.unregister(dropped);
globalThis.kept = kept;
`,
);

// reallyExit ends at once with the code, without the exit event.
runScript(
	"reallyExit",
	`process.on("exit", () => console.log("exit listener"));
process.stdout.write("before ");
process.reallyExit(3);
console.log("after");
`,
);

// loadEnvFile parses dotenv text into process.env without overwriting.
const envFile = join(dir, "test.env");
writeFileSync(
	envFile,
	"X2PM_A=1\nexport X2PM_B = two \n# comment\nX2PM_C='q # x'\nX2PM_D=\"line\\nnext\"\nX2PM_E=x # trailing\nX2PM_F=`bt`\nX2PM_KEEP=file\nX2PM_G=\nX2PM_H='a\nb'\nnot a pair\n",
);
process.env.X2PM_KEEP = "original";
console.log("loadEnvFile", process.loadEnvFile(envFile));
for (const key of ["A", "B", "C", "D", "E", "F", "KEEP", "G", "H", "MISSING"]) {
	console.log("env", key, JSON.stringify(process.env[`X2PM_${key}`]));
}
rmSync(dir, { recursive: true });
show("loadEnvFile missing", () => process.loadEnvFile("/no-such-dir-x2/x.env"));
show("loadEnvFile number", () => proc.loadEnvFile(1));

// The capture callback takes uncaught exceptions ahead of the uncaughtException event.
show("capture number", () => proc.setUncaughtExceptionCaptureCallback(1));
console.log("capture before", process.hasUncaughtExceptionCaptureCallback());
process.setUncaughtExceptionCaptureCallback((error: unknown) => console.log("captured", error instanceof Error ? error.message : error));
console.log("capture set", process.hasUncaughtExceptionCaptureCallback());
show("capture twice", () => process.setUncaughtExceptionCaptureCallback(() => {}));
const onUncaught = (error: Error) => console.log("event", error.message);
process.on("uncaughtException", onUncaught);
// An exception is uncaught only when a task of its own throws it: these zero-delay timers run in order.
setTimeout(() => {
	throw new Error("first");
});
setTimeout(() => {
	process.setUncaughtExceptionCaptureCallback(null);
	console.log("capture cleared", process.hasUncaughtExceptionCaptureCallback());
	throw new Error("second");
});
setTimeout(() => process.off("uncaughtException", onUncaught));
