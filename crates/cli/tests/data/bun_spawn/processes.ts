// RUN: %tiers %s
// STDOUT-FILE: processes.out
// ONLY: macos
// CWD: %t

// Bun.spawn / Bun.spawnSync semantics that need no web streams: exit codes and signals,
// spawnSync's result, stdin buffers and FileSink, timeouts, maxBuffer, kill, onExit, ref,
// resourceUsage, extra descriptors and many children at once.
import { closeSync, mkdirSync, openSync, readFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

const dir = join(tmpdir(), `bun-spawn-${process.pid}`);
mkdirSync(dir, { recursive: true });

// spawnSync results
const s = Bun.spawnSync(["sh", "-c", "echo out; echo err >&2; exit 2"]);
console.log(Object.keys(s).join(","), s.exitCode, s.success, s.signalCode, JSON.stringify(String(s.stdout)), JSON.stringify(String(s.stderr)), Buffer.isBuffer(s.stdout), typeof s.pid);
const ok = Bun.spawnSync({ cmd: ["true"] });
console.log(ok.exitCode, ok.success, Object.prototype.toString.call(ok.resourceUsage));
const killed = Bun.spawnSync(["sh", "-c", "kill -9 $$"]);
console.log(Object.keys(killed).join(","), killed.exitCode, killed.signalCode, killed.success);
const timed = Bun.spawnSync(["sleep", "5"], { timeout: 100 });
console.log(Object.keys(timed).join(","), timed.exitCode, timed.signalCode, timed.exitedDueToTimeout, timed.success);
const timedKill = Bun.spawnSync(["sleep", "5"], { timeout: 100, killSignal: "SIGKILL" });
console.log(timedKill.signalCode, timedKill.exitedDueToTimeout);
const notTimed = Bun.spawnSync(["true"], { timeout: 5000 });
console.log(notTimed.exitedDueToTimeout);
const maxbuf = Bun.spawnSync(["sh", "-c", "yes | head -c 1000000"], { maxBuffer: 10 });
console.log(maxbuf.exitCode, maxbuf.signalCode, maxbuf.exitedDueToMaxBuffer, maxbuf.stdout.length > 10);
const underMax = Bun.spawnSync(["echo", "hi"], { maxBuffer: 100 });
console.log(underMax.exitedDueToMaxBuffer, String(underMax.stdout));
console.log(String(Bun.spawnSync(["cat"], { stdin: Buffer.from("buffer in") }).stdout));
console.log(String(Bun.spawnSync(["cat"], { stdin: new TextEncoder().encode("bytes in").buffer }).stdout));
console.log(Bun.spawnSync(["cat"], { stdin: new Uint8Array(0) }).stdout.length);
const inherit = Bun.spawnSync(["echo", "inherited"], { stdout: "inherit" });
console.log(inherit.stdout, inherit.stderr.length);
const big = Bun.spawnSync(["head", "-c", "3000000", "/dev/zero"]);
console.log(big.stdout.length);
console.log(String(Bun.spawnSync(["sh", "-c", "echo $FOO-$BAR"], { env: { FOO: "foo", BAR: 1, BAZ: undefined } as any }).stdout).trim());
console.log(String(Bun.spawnSync(["pwd"], { cwd: "/" }).stdout).trim());
console.log(String(Bun.spawnSync(["sh", "-c", "echo $0"], { argv0: "renamed" }).stdout).trim());
process.env.X2_PROBE_VAR = "from process.env";
console.log(String(Bun.spawnSync(["sh", "-c", "echo $X2_PROBE_VAR"]).stdout).trim());
const ru = Bun.spawnSync(["true"]).resourceUsage;
console.log(Object.getOwnPropertyNames(Object.getPrototypeOf(ru)).sort().join(","), typeof ru.cpuTime.user, typeof ru.maxRSS, Object.getPrototypeOf(ru.cpuTime), Object.keys(ru.contextSwitches).join(","), Object.keys(ru.ops).join(","), Object.keys(ru.messages).join(","));

// async exit codes and signals
const p = Bun.spawn(["sh", "-c", "exit 3"]);
console.log(typeof p.pid, p.exitCode, p.signalCode, p.killed, p.connected, p.stdin, p.stderr, p.stdio, p.terminal, p.resourceUsage());
console.log(await p.exited, p.exitCode, p.signalCode, p.killed, Object.prototype.toString.call(p.resourceUsage()));
console.log(await p.exited, p.exited === p.exited);
for (const signal of [undefined, "SIGKILL", 2, "SIGUSR1"]) {
	const k = Bun.spawn(["sleep", "10"]);
	k.kill(signal as any);
	console.log(signal, k.killed, await k.exited, k.exitCode, k.signalCode, k.killed);
	k.kill();
}
const k0 = Bun.spawn(["sleep", "10"]);
console.log(k0.kill(0), k0.exitCode);
k0.kill(9);
await k0.exited;
const t = Bun.spawn(["sleep", "5"], { timeout: 50 });
console.log("timeout", await t.exited, t.signalCode, t.killed);
const t2 = Bun.spawn(["sleep", "5"], { timeout: 50, killSignal: "SIGKILL" });
console.log("timeout kill", await t2.exited, t2.signalCode);
const ac = new AbortController();
const a = Bun.spawn(["sleep", "5"], { signal: ac.signal });
ac.abort();
console.log("abort", await a.exited, a.signalCode, a.killed);

// onExit runs after the exited promise's reactions
let order: string[] = [];
const o = Bun.spawn(["sh", "-c", "exit 7"], {
	onExit(proc, code, signal, error) {
		order.push(`onExit ${proc === o} ${code} ${signal} ${error}`);
	},
});
o.exited.then(code => order.push(`exited ${code}`));
await o.exited;
await new Promise(r => setTimeout(r, 10));
console.log(order.join(" | "));
order = [];
const o2 = Bun.spawn(["sh", "-c", "kill -TERM $$"], { onExit: (_p, code, signal) => order.push(`onExit ${code} ${signal}`) });
await o2.exited;
await new Promise(r => setTimeout(r, 10));
console.log(order.join(" | "));

// stdin FileSink into a file
const outPath = join(dir, "cat.out");
const outFd = openSync(outPath, "w");
const c = Bun.spawn(["cat"], { stdin: "pipe", stdout: outFd });
closeSync(outFd);
const sink = c.stdin;
console.log(Object.prototype.toString.call(sink), typeof sink._getFd(), c.stdout === outFd || typeof c.stdout);
console.log(sink.write("abc"), sink.write(new Uint8Array([100])), sink.write(new ArrayBuffer(2)), sink.write("é😀"), sink.flush(), sink.flush());
try { sink.write(5 as any); } catch (e: any) { console.log(e.code, e.message); }
try { (sink.write as any)(); } catch (e: any) { console.log(e.code, e.message); }
const bigWrite = sink.write(Buffer.alloc(1 << 20, 97));
console.log(typeof bigWrite === "number" ? "number" : bigWrite instanceof Promise ? "promise" : bigWrite);
console.log(await bigWrite);
console.log(await sink.end(), sink.end(), sink.write("x"), sink.flush());
console.log(await c.exited, readFileSync(outPath).length);
const d2 = Bun.spawn(["true"], { stdin: "pipe" });
await d2.exited;
console.log(d2.stdin.write("x"), d2.stdin.flush(), d2.stdin.end());
const e2 = Bun.spawn(["sleep", "0.1"], { stdin: "pipe" });
e2.stdin.start({ highWaterMark: 4 });
console.log(e2.stdin.write("123456"), e2.stdin.close());
try { e2.stdin.write("1"); } catch (e: any) { console.log(e.name, e.message); }
await e2.exited;

// stdin from a buffer, stdout to a descriptor
const bufPath = join(dir, "buf.out");
const bufFd = openSync(bufPath, "w");
const b = Bun.spawn(["cat"], { stdin: Buffer.from("from a buffer\n"), stdout: bufFd });
closeSync(bufFd);
console.log(b.stdin, await b.exited, readFileSync(bufPath, "utf8"));

// extra descriptors
const x = Bun.spawn(["sh", "-c", "echo extra >&3"], { stdio: ["ignore", "ignore", "ignore", "pipe"] });
console.log(x.stdio.length, x.stdio.slice(0, 3), typeof x.stdio[3]);
await x.exited;

// inherit writes straight to our stdout, in order
await Bun.spawn(["echo", "child line"], { stdout: "inherit" }).exited;
console.log("after child");

// many children at once
const children = Array.from({ length: 64 }, (_, i) => Bun.spawn(["sh", "-c", `exit ${i % 7}`]));
const codes = await Promise.all(children.map(child => child.exited));
console.log(codes.reduce((sum, code) => sum + code, 0), children.every(child => child.killed));

// unref lets the program end before the child
const u = Bun.spawn(["sleep", "3"], { stdout: "ignore", stderr: "ignore" });
u.unref();
console.log("unref", u.exitCode);

// asyncDispose kills
{
	await using disposed = Bun.spawn(["sleep", "5"]);
	console.log(typeof disposed[Symbol.asyncDispose]);
}
console.log("done");
