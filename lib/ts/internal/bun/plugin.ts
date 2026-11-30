// Runtime Bun.plugin, not the build plugin API. See Bun v1.4.4 BunPlugin.cpp,
// ModuleLoader.rs (plugin_namespace_and_path), and VirtualMachine.rs (run_on_resolve).
import { enablePlugins, isBuiltin, loader as fileLoader } from "internal:modules";
import { promiseState } from "internal:bun-test-native";
import { fileURLToPath } from "node:url";
import { ObjectDefineProperty } from "internal:primordials";

// biome-ignore lint/suspicious/noExplicitAny: JS plugins supply arbitrary objects and callbacks.
type Dynamic = any;
type Callback = (...args: Dynamic[]) => Dynamic;
type Hook = { filter: RegExp; callback: Callback };
type HookMap = Map<string, Hook[]>;
type Resolution = { path: string; namespace: string };
type Receipt = { loader: string; contents?: string | ArrayBufferView; exports?: object };

const resolvers: HookMap = new Map();
const loaders: HookMap = new Map();
const modules = new Map<string, Callback>();
// -1 before registration and after clearAll; otherwise the published file capabilities.
let installed = -1;

function enable(id?: string): void {
	// Supplying an ID also evicts an already loaded instance of builder.module(id).
	// A named-namespace loader must not send every ordinary disk file through loadHook.
	// Factories can claim ordinary IDs before either namespace's filter list.
	const fileHooks = modules.size ? 3 : (resolvers.has("file") ? 1 : 0) | (loaders.has("file") ? 2 : 0);
	if (fileHooks !== installed || id !== undefined) {
		enablePlugins(resolveHook, loadHook, id, fileHooks);
		installed = fileHooks;
	}
}

function object(value: unknown): boolean {
	return (typeof value === "object" && value !== null) || typeof value === "function";
}

function append(hooks: HookMap, name: string, count: number, options: Dynamic, callback: Dynamic): void {
	if (count < 2) throw new Error(`${name}() requires at least 2 arguments`);
	const filter = options.filter;
	if (!(filter instanceof RegExp)) throw new Error(`${name}() expects first argument to be an object with a filter RegExp`);
	const ns = options.namespace;
	const namespace = typeof ns === "string" ? ns : "file";
	if (!namespace.length || /[^a-zA-Z0-9_/@-]/.test(namespace)) throw new Error("namespace can only contain letters, numbers, dashes, or underscores");
	if (typeof callback !== "function") throw new Error(`${name}() expects second argument to be a function`);
	let group = hooks.get(namespace);
	if (!group) hooks.set(namespace, group = []);
	// Bun keeps the native pattern and flags, not the user's exec/test or mutable lastIndex.
	group.push({ filter: new RegExp(filter), callback });
	enable();
}

function onLoad(this: unknown, options: unknown, callback: unknown = undefined): unknown {
	append(loaders, "onLoad", arguments.length, options, callback);
	return this;
}

function onResolve(this: unknown, options: unknown, callback: unknown = undefined): unknown {
	append(resolvers, "onResolve", arguments.length, options, callback);
	return this;
}

function module(this: unknown, id: unknown, factory: unknown = undefined): unknown {
	if (arguments.length < 2) throw new Error("module() needs 2 arguments: a module ID and a function to call");
	if (typeof id !== "string") throw new Error("module() expects first argument to be a string for the module ID");
	if (typeof factory !== "function") throw new Error("module() expects second argument to be a function");
	if (!id.length) throw new Error("virtual module cannot be blank");
	if (isBuiltin(id)) throw new Error(`module() cannot be used to override builtin module "${id}"`);
	if (id.startsWith(".")) throw new Error('virtual module cannot start with "."');
	modules.set(id, factory as Callback);
	enable(id);
	return this;
}

export function plugin(options: Dynamic): unknown {
	if (!arguments.length) throw new TypeError("plugin needs at least one argument (an object)");
	if (!object(options)) throw new TypeError("plugin needs an object as first argument");
	const setup = options.setup;
	if (typeof setup !== "function") throw new TypeError("plugin needs a setup() function");
	if ("target" in options) {
		const target = String(options.target);
		if (target !== "bun" && target !== "node" && target !== "browser") throw new TypeError("plugin target must be one of 'node', 'bun' or 'browser'");
	}
	const builder = { target: "bun" };
	Object.defineProperties(builder, {
		onLoad: { value: onLoad, writable: true, enumerable: true },
		onResolve: { value: onResolve, writable: true, enumerable: true },
		module: { value: module, writable: true, enumerable: true },
	});
	const result = setup(builder);
	return result instanceof Promise ? result : undefined;
}

function clearAll(): void {
	resolvers.clear();
	loaders.clear();
	modules.clear();
	if (installed !== -1) enablePlugins();
	installed = -1;
}
ObjectDefineProperty(plugin, "clearAll", { value: clearAll, enumerable: true, writable: true });

const nativeTest = RegExp.prototype.test;
function matches(hook: Hook, path: string): boolean {
	hook.filter.lastIndex = 0;
	return nativeTest.call(hook.filter, path);
}

function firstLoad(namespace: string, path: string): Callback | undefined {
	const group = loaders.get(namespace);
	if (group) for (const hook of group) if (matches(hook, path)) return hook.callback;
	return undefined;
}

// Bun does not send extensionless bare package names, './dir', or '../foo' to onResolve.
// A letter/non-ASCII character after the last '.' anywhere suffices (even 'a.b/c'),
// as does a namespace prefix. It is the *specifier*, not the importer, that selects the group.
function eligible(specifier: string, colon: number): boolean {
	if (colon >= 0 && !specifier.startsWith("/")) return true;
	const dot = specifier.lastIndexOf(".");
	if (dot < 0) return false;
	const c = specifier.charCodeAt(dot + 1);
	return (c >= 65 && c <= 90) || (c >= 97 && c <= 122) || c > 127;
}

function splitId(id: string): Resolution {
	const colon = id.indexOf(":");
	if (colon <= 0 || id.startsWith("/") || id.startsWith("file:")) return { path: id, namespace: "file" };
	return { path: id.slice(colon + 1), namespace: id.slice(0, colon) };
}

export function resolveHook(specifier: string, importer: string): Resolution | undefined {
	if (specifier.startsWith("file://")) specifier = fileURLToPath(specifier);
	if (modules.has(specifier)) return splitId(specifier);
	const colon = specifier.indexOf(":");
	if (!eligible(specifier, colon)) return undefined;
	const namespace = colon > 0 ? specifier.slice(0, colon) : "file";
	const path = colon > 0 ? specifier.slice(colon + 1) : specifier;
	const group = resolvers.get(namespace);
	if (group) {
		const query = importer.indexOf("?");
		if (query >= 0) importer = importer.slice(0, query);
		// Appending/clearing hooks inside a callback does not change the current dispatch.
		const length = group.length;
		for (let i = 0; i < length; i++) {
			const hook = group[i];
			if (!matches(hook, path)) continue;
			const callback = hook.callback;
			let result = callback({ path, importer });
			if (result instanceof Promise) {
				const [status, value] = promiseState(result);
				if (status === 0) throw new TypeError("onResolve() doesn't support pending promises yet");
				if (status === 2) result.catch(() => undefined);
				result = value;
			}
			if (result == null) continue;
			if (!object(result)) throw new TypeError("onResolve() expects an object returned");
			const resolved = result.path;
			if (resolved == null) break;
			if (typeof resolved !== "string") throw new Error('Expected "path" to be a string in onResolve plugin');
			if (!resolved.length) throw new Error('Expected "path" to be a non-empty string in onResolve plugin');
			if (resolved === "." || resolved === ".." || resolved === "..." || resolved === " ") throw new Error('"path" is invalid in onResolve plugin');
			const target = result.namespace;
			if (target !== undefined && typeof target !== "string") throw new Error('Expected "namespace" to be a string');
			if (!target || target === "file") {
				if (modules.has(resolved)) return splitId(resolved);
				return { path: resolved.startsWith("file://") ? fileURLToPath(resolved) : resolved, namespace: "file" };
			}
			return { path: resolved, namespace: target };
		}
	}
	// A custom namespace (longer than a drive letter) needs no onResolve if an onLoad
	// can serve it. Ordinary file paths still go through the native filesystem resolver.
	if (colon > 1 && namespace !== "file" && !isBuiltin(specifier) && firstLoad(namespace, path)) return { path, namespace };
	return undefined;
}

function inferredLoader(path: string): string {
	const loader = fileLoader(path);
	if (loader === "file") return "js";
	if (loader !== "js") return loader;
	if (path.endsWith(".ts") || path.endsWith(".mts") || path.endsWith(".cts")) return "ts";
	if (path.endsWith(".tsx")) return "tsx";
	if (path.endsWith(".jsx")) return "jsx";
	if (path.endsWith(".yaml") || path.endsWith(".yml")) return "yaml";
	if (path.endsWith(".md")) return "md";
	if (path.endsWith(".xml")) return "xml";
	return "js";
}

function receipt(result: Dynamic, path: string): Receipt {
	const given = result.loader;
	let loader: string;
	if (given == null) loader = inferredLoader(path);
	else {
		loader = String(given);
		switch (loader) {
			case "object": {
				const exports = result.exports;
				if (!object(exports)) throw new TypeError('"object" loader must return an "exports" object');
				return { loader, exports };
			}
			case "js": case "jsx": case "ts": case "tsx": case "json": case "toml": case "yaml": case "xml": case "md": break;
			default: throw new Error('Expected loader to be one of "js", "jsx", "object", "ts", "tsx", "toml", "yaml", "json", "xml", or "md"');
		}
	}
	const contents = result.contents;
	if (typeof contents !== "string" && !ArrayBuffer.isView(contents)) throw new Error('Expected "contents" to be a string or an ArrayBufferView');
	return { loader, contents };
}

export function loadHook(path: string, namespace: string): Receipt | Promise<Receipt> | undefined {
	const id = namespace === "file" ? path : `${namespace}:${path}`;
	const factory = modules.get(id);
	const callback = factory || firstLoad(namespace, path);
	if (!callback) return undefined;
	let result = factory ? factory() : callback({ path });
	if (result instanceof Promise) {
		const [status, value] = promiseState(result);
		if (status !== 1) return result.then((resolved: Dynamic) => {
			if (!object(resolved)) throw new Error("Expected module mock to return an object");
			return receipt(resolved, path);
		});
		result = value;
	}
	if (!object(result)) throw new TypeError(factory ? "virtual module expects an object returned" : "onLoad() expects an object returned");
	return receipt(result, path);
}
