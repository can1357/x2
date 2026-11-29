// RUN: %tiers %s
// STDOUT-FILE: terminal.out
// ONLY: macos
// CWD: %t

// Bun.Terminal and Bun.spawn({ terminal }).
const show = (label: string, f: () => unknown) => {
	try {
		console.log(label, "ok", f());
	} catch (e: any) {
		console.log(label, "ERR", e?.name, JSON.stringify(e?.message));
	}
};
show("no options", () => new (Bun.Terminal as any)());
show("number", () => new (Bun.Terminal as any)(5));
show("long name", () => new Bun.Terminal({ name: "x".repeat(200) } as any));
const t = new Bun.Terminal({ cols: 100, rows: 40 } as any);
console.log(Object.prototype.toString.call(t), t.closed, t.inputFlags, t.outputFlags, t.localFlags, t.controlFlags);
console.log(Object.getOwnPropertyNames(Object.getPrototypeOf(t)).sort().join(","));
show("write 0", () => t.write(""));
show("write str", () => t.write("abc"));
show("write bytes", () => t.write(new Uint8Array([1, 2])));
show("write none", () => (t.write as any)());
show("write num", () => t.write(5 as any));
show("resize bad", () => t.resize(0, 10));
show("resize bad rows", () => t.resize(10, 70000));
show("resize", () => t.resize(120, 50));
show("raw", () => t.setRawMode(true));
console.log("raw lflags", t.localFlags !== 1487);
show("cooked", () => t.setRawMode(false));
const flags = t.localFlags;
t.localFlags = flags & ~8;
console.log("set lflags", t.localFlags === (flags & ~8));
t.close();
console.log(t.closed, t.inputFlags);
show("write closed", () => t.write("x"));
show("resize closed", () => t.resize(10, 10));
show("raw closed", () => t.setRawMode(true));
show("close twice", () => t.close());

// A child on an inline terminal
let output = "";
let exitArgs: unknown[] = [];
const p = Bun.spawn(["sh", "-c", "stty size; tty >/dev/null && echo is-a-tty; printf 'a\\nb\\n'"], {
	terminal: {
		cols: 77,
		rows: 33,
		data(term: unknown, chunk: Uint8Array) {
			output += Buffer.from(chunk).toString();
		},
		exit(term: unknown, code: number, signal: unknown) {
			exitArgs = [term === p.terminal, code, signal];
		},
	} as any,
});
console.log(p.stdin, p.stdout, p.stderr, Object.prototype.toString.call(p.terminal));
console.log(await p.exited);
await new Promise(r => setTimeout(r, 50));
console.log(JSON.stringify(output), JSON.stringify(exitArgs));
show("reuse inline", () => Bun.spawn(["true"], { terminal: p.terminal as any }));

// A reusable terminal object
let reused = "";
const shared = new Bun.Terminal({ data: (_t: unknown, chunk: Uint8Array) => { reused += Buffer.from(chunk).toString(); } } as any);
await Bun.spawn(["echo", "one"], { terminal: shared }).exited;
await Bun.spawn(["echo", "two"], { terminal: shared }).exited;
await new Promise(r => setTimeout(r, 50));
console.log(JSON.stringify(reused));
shared.close();
show("closed terminal", () => Bun.spawn(["true"], { terminal: shared }));
