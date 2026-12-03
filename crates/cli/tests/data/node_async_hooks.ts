// RUN: %s
// STDOUT: throw inner outer kept
// STDOUT: resource outer,scope,true fn:arg:outer 0 17 root request
// STDOUT: tasks A/A/A/A/A/A/A/A/A B/B/B/B/B/B/B/B/B root C root
// STDOUT: disable old true
// STDOUT: same new
// STDOUT: hooks 2:TickObject:0:41:tick 42:tick 0 0 26
// STDOUT: reactions early:ok:1,early:err:2,late:ok:1,late:err:2
// STDERR: empty.out
import hooks, { AsyncLocalStorage, AsyncResource, createHook } from "node:async_hooks";

const storage = new AsyncLocalStorage({ defaultValue: "root", name: "request" });
const tag = new AsyncLocalStorage();
const read = () => storage.getStore();
const ctx = storage.run("outer", () => {
	try {
		storage.run("inner", () => { tag.enterWith("kept"); throw new Error(read()); });
	} catch (e) { console.log("throw", e.message, read(), tag.getStore()); }
	const scope = storage.withScope("scope");
	const saved = AsyncLocalStorage.snapshot();
	scope[Symbol.dispose]();
	scope.dispose();
	return [read(), saved(read), storage.exit(read) === undefined, new AsyncResource("req", { triggerAsyncId: 17 })];
});
const resource = ctx.pop();
const bound = resource.bind(function (arg) { return `${this.label}:${arg}:${read()}`; });
console.log("resource", ctx.join(","), bound.call({label: "fn"}, "arg"), resource.asyncId(), resource.triggerAsyncId(), read(), storage.name);

const { promise: gate, resolve: release } = Promise.withResolvers();
async function task(label) {
	const values = [read()];
	await gate;
	values.push(read());
	await 0;
	values.push(read());
	values.push(await Promise.resolve().then(read));
	// Read inside each callback, not only after its enclosing await.
	values.push(await new Promise(resolve => process.nextTick(() => resolve(read()))));
	values.push(await new Promise(resolve => queueMicrotask(() => resolve(read()))));
	values.push(await new Promise(resolve => setTimeout(() => resolve(read()), 1)));
	values.push(await new Promise(resolve => setImmediate(() => resolve(read()))));
	try { await Promise.reject(label); } catch { values.push(read()); }
	return values.join("/");
}
const first = storage.run("A", task, "A");
const second = storage.run("B", task, "B");
const third = gate.then(read);
const fourth = storage.run("C", () => gate.then(read));
storage.run("producer", release);
console.log("tasks", (await Promise.all([first, second, third, fourth])).join(" "), read());

const keep = new AsyncLocalStorage();
keep.enterWith("old");
const before = AsyncLocalStorage.snapshot();
keep.run("temp", () => {});
const after = AsyncLocalStorage.snapshot();
keep.disable();
console.log("disable", before(() => keep.getStore()), after(() => keep.getStore()) === undefined);
keep.run(undefined, () => keep.enterWith("new"));
console.log("same", keep.getStore());

const seen = [];
const hook = createHook({init(id, type, trigger, tick) {
	seen.push([id, type, trigger, tick.args[0], read()].join(":"));
	tick.args[0] += 1;
}});
const observed = storage.run("tick", () => new Promise(resolve => {
	hook.enable().enable();
	process.nextTick(v => resolve(`${v}:${read()}`), 41);
	hook.disable().disable();
}));
console.log("hooks", seen.join(","), await observed, hooks.executionAsyncId(), hooks.triggerAsyncId(), hooks.asyncWrapProviders.PROMISE);

// Pending and already-settled reactions choose the same branch and keep the
// subscriber's context and chosen callback alive until their FIFO turn.
const ok = Promise.withResolvers(), bad = Promise.withResolvers();
const reactions = [];
function subscribe(label) {
	storage.run(label, () => {
		const record = (branch, v) => reactions.push(`${read()}:${branch}:${v}`);
		const fulfilled = v => record("ok", v), rejected = v => record("err", v);
		ok.promise.then(fulfilled, rejected);
		bad.promise.then(fulfilled, rejected);
	});
}
subscribe("early");
storage.run("producer", () => { ok.resolve(1); bad.reject(2); });
subscribe("late");
Bun.gc(true);
await 0;
console.log("reactions", reactions.join(","));
