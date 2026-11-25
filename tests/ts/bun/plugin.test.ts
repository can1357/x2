import { plugin } from "bun";
import { afterEach, expect, test } from "bun:test";

// These imports must occur after setup/clearAll: they exercise the runtime module loader itself.
afterEach(() => plugin.clearAll());

test("setup receives the runtime builder, with synchronous side effects and the original async receipt", async () => {
	expect(Bun.plugin).toBe(plugin);
	let builder;
	const pending = Promise.resolve(42);
	const returned = plugin({ name: "builder", target: "browser", setup(b) {
		builder = b;
		expect(Object.keys(b)).toEqual(["target", "onLoad", "onResolve", "module"]);
		expect(b.target).toBe("bun");
		return pending;
	} });
	expect(returned).toBe(pending);
	expect(await returned).toBe(42);
	expect(plugin({ name: "sync", setup() { return 3; } })).toBe(undefined);
	expect(builder.onLoad({ namespace: "@test/ns", filter: /^entry$/ }, () => ({ exports: { n: 3 }, loader: "object" }))).toBe(builder);
	expect((await import("@test/ns:entry")).n).toBe(3);
	expect(() => builder.onLoad({ filter: "not a RegExp" }, () => ({}))).toThrow("filter RegExp");
	expect(() => builder.onResolve({ namespace: "invalid:scope", filter: /.*/ }, () => ({}))).toThrow("namespace");
	expect(() => builder.module("fs", () => ({}))).toThrow("builtin module");
	expect(() => builder.module("./virtual", () => ({}))).toThrow('cannot start with "."');
});

test("resolve scopes follow the specifier; JS loaded by a plugin imports a real object module", async () => {
	const calls: string[] = [];
	const filter = /^\.\/x2-plugin-example\.zzz$/gi;
	filter.lastIndex = 12;
	filter.test = () => { throw new Error("user RegExp.test was called"); };
	const token = {};
	let setValue;
	plugin({ name: "runtime-host", setup(build) {
		build.onResolve({ namespace: "wrong", filter: /.*/ }, () => { throw new Error("resolver in wrong scope"); });
		build.onLoad({ namespace: "wrong", filter: /.*/ }, () => { throw new Error("loader in wrong scope"); });
		build.onResolve({ filter: /^path$/ }, () => { throw new Error("extensionless bare name must bypass onResolve"); });
		build.onResolve({ namespace: "file", filter }, args => {
			expect(Object.keys(args)).toEqual(["path", "importer"]);
			expect(args.importer.endsWith("plugin.test.ts")).toBe(true);
			calls.push(args.path);
			return null;
		});
		build.onResolve({ filter }, () => ({ path: "wrapper", namespace: "x2-plugin" }));
		build.onResolve({ namespace: "x2-host", filter: /^one$/ }, args => {
			calls.push(`${args.importer} -> ${args.path}`);
			return { path: "implementation", namespace: "x2-host" };
		});
		build.onLoad({ namespace: "x2-host", filter: /^implementation$/ }, async args => {
			expect(Object.keys(args)).toEqual(["path"]);
			await Promise.resolve();
			return { loader: "object", exports: { token, bind(fn) { setValue = fn; } } };
		});
		build.onLoad({ namespace: "x2-plugin", filter: /^wrapper$/ }, () => ({ loader: "js", contents: new TextEncoder().encode(
			'import { bind, token } from "x2-host:one"; export { token }; export let value = 1; bind(next => { value = next; });',
		) }));
	} });
	const pkg = "path";
	expect(typeof (await import(pkg)).join).toBe("function");
	const name = "./x2-plugin-EXAMPLE.zzz";
	const result = await import(name);
	expect(result.token).toBe(token);
	expect(result.value).toBe(1);
	setValue(13);
	expect(result.value).toBe(13);
	expect(calls).toEqual([name, "x2-plugin:wrapper -> one"]);
	expect(filter.lastIndex).toBe(12);
});

test("async setup registers a file onLoad after suspension; a declining onResolve preserves disk resolution", async () => {
	const relative = "./fixtures/plugin-file.mjs";
	let resolved = false;
	await plugin({ name: "file-loader", async setup(build) {
		await Promise.resolve();
		build.onResolve({ filter: /^\.\/fixtures\/plugin-file\.mjs$/ }, () => {
			resolved = true;
			// The first file loader becomes eligible during this very resolution.
			build.onLoad({ namespace: "file", filter: /\/fixtures\/plugin-file\.mjs$/ }, ({ path }) => {
				expect(path.startsWith("/")).toBe(true);
				return { contents: "export const source = 'plugin';", loader: "js" };
			});
		});
	} });
	expect((await import(relative)).source).toBe("plugin");
	expect(resolved).toBe(true);
});

test("module factories run once per registration, clearAll releases unfetched factories and hooks", async () => {
	const id = "@x2-plugin/virtual-runtime-fixture";
	let calls = 0;
	let builder;
	plugin({ name: "virtuals", setup(b) {
		builder = b;
		expect(b.module(id, (...args) => {
			expect(args.length).toBe(0);
			return { loader: "object", exports: { n: ++calls } };
		})).toBe(b);
	} });
	const first = await import(id);
	expect(first.n).toBe(1);
	expect((await import(id)).n).toBe(1);
	builder.module(id, async () => ({ loader: "js", contents: `export const n = ${++calls}` }));
	expect((await import(id)).n).toBe(2);
	expect(first.n).toBe(1);
	const missing = "./x2-plugin-not-on-disk.zzz";
	builder.onResolve({ filter: /^\.\/x2-plugin-not-on-disk\.zzz$/ }, () => ({ path: id }));
	expect((await import(missing)).n).toBe(2);
	builder.module("x2-absent:gone", () => ({ exports: {}, loader: "object" }));
	expect(plugin.clearAll()).toBe(undefined);
	await expect(import("x2-absent:gone")).rejects.toThrow();
	await expect(import(missing)).rejects.toThrow();
});

test("invalid resolve/load receipts and loader rejections are reported to the importer", async () => {
	plugin({ name: "receipt-errors", setup(b) {
		b.onResolve({ namespace: "x2-errors", filter: /^pending$/ }, () => new Promise(() => {}));
		b.onResolve({ namespace: "x2-errors", filter: /^empty-path$/ }, () => ({ path: "" }));
		b.onLoad({ namespace: "x2-errors", filter: /^bad-object$/ }, () => ({ loader: "object", exports: 1 }));
		b.onLoad({ namespace: "x2-errors", filter: /^bad-code$/ }, () => ({ loader: "js", contents: new ArrayBuffer(1) }));
		b.onLoad({ namespace: "x2-errors", filter: /^bad-loader$/ }, () => ({ loader: "unknown", contents: "" }));
		b.onLoad({ namespace: "x2-errors", filter: /^first$/ }, () => undefined);
		b.onLoad({ namespace: "x2-errors", filter: /^first$/ }, () => ({ loader: "object", exports: {} }));
		b.onLoad({ namespace: "x2-errors", filter: /^rejected$/ }, async () => { throw new Error("from plugin callback"); });
	} });
	for (const [path, message] of [
		["pending", "doesn't support pending promises"], ["empty-path", "non-empty string"],
		["bad-object", 'must return an "exports" object'], ["bad-code", "a string or an ArrayBufferView"],
		["bad-loader", "Expected loader to be one of"], ["first", "onLoad() expects an object returned"],
		["rejected", "from plugin callback"],
	]) {
		await expect(import(`x2-errors:${path}`)).rejects.toThrow(message);
	}
});
