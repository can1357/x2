// RUN: %tiers %s
// STDOUT-FILE: streams.out
// ONLY: macos
// CWD: %t

// Bun.spawn's stdout/stderr as ReadableStreams and stdin from web bodies (needs the web
// streams globals).
const p = Bun.spawn(["sh", "-c", "echo hi; echo err >&2; exit 3"], { stderr: "pipe" });
console.log(Object.prototype.toString.call(p.stdout), p.stdout === p.readable, p.stdout === p.stdout);
console.log(await p.exited, await p.stdout.text(), await new Response(p.stderr).text());

// large output through the stream, read while the child runs
const big = Bun.spawn(["sh", "-c", "head -c 5000000 /dev/zero"]);
let total = 0;
for await (const chunk of big.stdout) total += chunk.length;
console.log("big", total, await big.exited);

// output buffered before the stream is asked for
const early = Bun.spawn(["printf", "early"]);
await early.exited;
await new Promise(r => setTimeout(r, 20));
console.log(await early.stdout.text());

// stdin from web bodies
const fromBlob = Bun.spawn(["cat"], { stdin: new Blob(["blob in"]) });
console.log(await fromBlob.stdout.text(), fromBlob.stdin);
const fromResponse = Bun.spawn(["cat"], { stdin: new Response("response in") });
console.log(await fromResponse.stdout.text());
const stream = new ReadableStream({
	start(controller) {
		controller.enqueue("stream ");
		controller.enqueue(new TextEncoder().encode("in"));
		controller.close();
	},
});
const fromStream = Bun.spawn(["cat"], { stdin: stream });
console.log(fromStream.stdin === stream, await fromStream.stdout.text());
console.log(String(Bun.spawnSync(["cat"], { stdin: new Blob(["sync blob"]) }).stdout));
console.log(String(Bun.spawnSync(["cat"], { stdin: new Response("sync response") }).stdout));
for (const [label, f] of [
	["blob stdout", () => Bun.spawn(["true"], { stdout: new Blob(["x"]) as any })],
	["empty blob", () => Bun.spawn(["cat"], { stdin: new Blob([]) }).stdin],
	["stream sync", () => Bun.spawnSync(["cat"], { stdin: new ReadableStream() as any })],
	["stream fd3", () => Bun.spawn(["true"], { stdio: [null, null, null, new ReadableStream() as any] })],
	["response sync stream", () => Bun.spawnSync(["cat"], { stdin: new Response(new ReadableStream()) as any })],
	["response stdout", () => Bun.spawn(["true"], { stdout: new Response(new ReadableStream()) as any })],
	["used response", () => {
		const r = new Response("x");
		r.text();
		return Bun.spawn(["cat"], { stdin: r });
	}],
] as const) {
	try {
		const r: any = (f as () => unknown)();
		console.log(label, "ok", r === undefined ? r : Object.prototype.toString.call(r));
	} catch (e: any) {
		console.log(label, "ERR", e?.name, e?.code, JSON.stringify(e?.message));
	}
}

// a pipe nobody reads does not hold the program after the child exits
const unread = Bun.spawn(["sh", "-c", "head -c 200000 /dev/zero"]);
console.log("unread", await unread.exited);

// maxBuffer on an async child kills it
const capped = Bun.spawn(["sh", "-c", "yes"], { maxBuffer: 1000 });
console.log("capped", await capped.exited, capped.signalCode);

// lazy readers start when read
const lazy = Bun.spawn(["echo", "lazy"], { lazy: true });
console.log(await lazy.stdout.text(), await lazy.exited);
