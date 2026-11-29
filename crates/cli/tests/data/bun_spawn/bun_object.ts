// RUN: %tiers %s
// STDOUT-FILE: bun_object.out
// ONLY: macos
// CWD: %t

// The Bun global and the `bun` module: members, attributes, utilities.
import * as B from "bun";
import BunDefault, { spawn, which, version } from "bun";
import { createRequire } from "node:module";
import { realpathSync } from "node:fs";

const require = createRequire(process.argv[1]);

const show = (label: string, f: () => unknown) => {
	try {
		const r = f();
		console.log(label, "ok", r);
	} catch (e: any) {
		console.log(label, "ERR", e?.name, e?.code, JSON.stringify(e?.message));
	}
};
const d = (o: object, k: PropertyKey) => {
	const x = Object.getOwnPropertyDescriptor(o, k);
	if (!x) return `${String(k)}: none`;
	return `${String(k)}: ${Object.entries(x).map(([a, b]) => `${a}=${a === "value" || a === "get" || a === "set" ? typeof b : b}`).join(",")}`;
};
for (const k of ["spawn", "spawnSync", "which", "argv", "main", "cwd", "env", "isMainThread", "gc", "sleepSync", "unsafe", "version", "revision", "version_with_sha", "Terminal"]) console.log(d(Bun, k));
console.log(d(globalThis, "Bun"), d(Bun, Symbol.toStringTag));
console.log(String(Bun), Object.getPrototypeOf(Bun) === Object.prototype);
console.log(BunDefault === Bun, require("bun") === Bun, B.spawn === Bun.spawn, spawn === Bun.spawn, which === Bun.which, version === Bun.version);
console.log(Bun.version, Bun.revision, Bun.version_with_sha);
console.log(Bun.env === process.env, Bun.argv === process.argv, Bun.isMainThread);
console.log(Bun.cwd === process.cwd(), Bun.main === realpathSync(process.argv[1]));
Bun.main = "custom";
console.log(Bun.main);
console.log(Bun.spawn.length, Bun.spawnSync.length, Bun.which.length, Bun.gc.length, Bun.sleepSync.length);
console.log(Bun.spawn.name, Bun.spawnSync.name, Bun.which.name, Bun.gc.name, Bun.sleepSync.name);
console.log(Object.keys(Bun.unsafe).join(","), Object.keys(Bun.unsafe).map(k => (Bun.unsafe as any)[k].length).join(","));
console.log(Object.prototype.toString.call(Bun.unsafe));

// which
show("which ls", () => Bun.which("ls") === "/bin/ls" || Bun.which("ls") === "/usr/bin/ls");
show("which nope", () => Bun.which("definitely-not-a-command-xyz"));
show("which empty", () => Bun.which(""));
show("which null", () => Bun.which(null as any));
show("which 5", () => Bun.which(5 as any));
show("which PATH", () => Bun.which("sh", { PATH: "/bin" }));
show("which PATH empty", () => Bun.which("sh", { PATH: "" }));
show("which PATH 5", () => Bun.which("sh", { PATH: 5 as any }));
show("which abs", () => Bun.which("/bin/sh"));
show("which abs missing", () => Bun.which("/bin/definitely-not-here"));
show("which rel", () => Bun.which("bin/sh", { cwd: "/" }));
show("which dotrel", () => Bun.which("./bin/sh", { cwd: "/" }));
show("which dir", () => Bun.which("/bin"));
show("which long", () => Bun.which("x".repeat(5000)));
show("which opts 5", () => Bun.which("sh", 5 as any) !== null);

// sleepSync
show("sleepSync str", () => Bun.sleepSync("5" as any));
show("sleepSync none", () => (Bun.sleepSync as any)());
show("sleepSync neg", () => Bun.sleepSync(-1));
show("sleepSync neg frac", () => Bun.sleepSync(-1.5));
show("sleepSync frac", () => Bun.sleepSync(1.9));
show("sleepSync NaN", () => Bun.sleepSync(NaN));
show("sleepSync bigint", () => Bun.sleepSync(5n as any));
const t0 = performance.now();
Bun.sleepSync(30);
console.log("slept", performance.now() - t0 >= 29);

// gc
show("gc", () => typeof Bun.gc(true));
show("gc young", () => typeof Bun.gc());
show("gc str", () => typeof Bun.gc("x" as any));

// unsafe
const u = Bun.unsafe;
show("abts u8", () => u.arrayBufferToString(new Uint8Array([104, 105, 0xe9])));
show("abts ab", () => u.arrayBufferToString(new Uint8Array([0xe9, 0x41]).buffer));
show("abts u16", () => u.arrayBufferToString(new Uint16Array([104, 0x263a])));
show("abts i16", () => u.arrayBufferToString(new Int16Array([104, 105])));
show("abts u16 empty", () => u.arrayBufferToString(new Uint16Array(0)));
show("abts u32", () => u.arrayBufferToString(new Uint32Array([0x41424344])));
show("abts dv", () => u.arrayBufferToString(new DataView(new ArrayBuffer(2)) as any));
show("abts 5", () => u.arrayBufferToString(5 as any));
show("abts str", () => u.arrayBufferToString("x" as any));
show("gcal 2", () => u.gcAggressionLevel(2));
show("gcal none", () => u.gcAggressionLevel());
show("gcal 0", () => u.gcAggressionLevel(0));
show("gcal str", () => u.gcAggressionLevel("1" as any));
show("gcal 7", () => u.gcAggressionLevel(7));
show("gcal nan", () => u.gcAggressionLevel("x" as any));
show("gcal after", () => u.gcAggressionLevel());
show("jit 0", () => u.setJITPolicy(0));
show("jit inf", () => u.setJITPolicy(Infinity));
show("jit 2", () => u.setJITPolicy(2));
show("jit str", () => u.setJITPolicy("3" as any));
show("jit none", () => (u.setJITPolicy as any)());
show("footprint", () => (u.memoryFootprint() ?? 0) > 1e6);
