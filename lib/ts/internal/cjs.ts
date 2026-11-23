// internal:cjs — Node's CommonJS loader (lib/internal/modules/cjs/loader.js) with Bun's
// resolution: `Module`, `require` and its cache, `.json`/`.jsonc`/`.toml`/`.txt` files (and
// `bunfig.toml` `[loader]` mappings), and `require` of ES modules (their namespace).
//
// A CommonJS file's code binds its wrapper names itself: its prologue calls `wrapperArgs`
// (crates/vm/src/js_runtime/commonjs.rs). `Module#load` evaluates a file through the
// `internal:modules` natives: `run(filename)` runs a CommonJS file, whose prologue claims
// `pending`, or imports an ES module and returns its namespace; `builtin(specifier)` is the
// exports of the built-in library module `specifier` (`node:fs`, `bun:ffi`), `has(specifier)`
// whether it exists. Requests resolve through the VM's shared resolver (`resolve(request,
// fromDir, true)`, crates/vm/src/js_runtime/resolve.rs: builtins and Bun's npm aliases,
// `tsconfig.json` `paths`/`baseUrl`, files, `node_modules` and package `exports`/`imports`
// under the `require` conditions); `loader(filename)` and `loadData(filename, loader)` give
// Bun's loader for a file and a data file's value.
//
// `require` and `require.resolve` consult the module mocks of `bun:test` (`setModuleMocks`)
// before resolving a request. A `.node` file is a Node-API addon, loaded by `process.dlopen`
// (`internal:napi`).
//
// Not supported: `NODE_PATH` and the global folders.

import * as builtins from "py:builtins";
import * as os from "py:os";
import * as natives from "internal:modules";
import { codedError } from "internal:errors";
import { dlopen } from "internal:napi";
import { validateString } from "internal:validators";

/** A JS or Python value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

/** Node's built-in module ids (`require("module").builtinModules`). */
export const builtinModules: string[] = [
	"_http_agent", "_http_client", "_http_common", "_http_incoming", "_http_outgoing", "_http_server",
	"_tls_common", "_tls_wrap", "assert", "assert/strict", "async_hooks", "buffer", "child_process",
	"cluster", "console", "constants", "crypto", "dgram", "diagnostics_channel", "dns", "dns/promises",
	"domain", "events", "fs", "fs/promises", "http", "http2", "https", "inspector", "inspector/promises",
	"module", "net", "os", "path", "path/posix", "path/win32", "perf_hooks", "process", "punycode",
	"querystring", "readline", "readline/promises", "repl", "stream", "stream/consumers",
	"stream/promises", "stream/web", "string_decoder", "sys", "timers", "timers/promises", "tls",
	"trace_events", "tty", "url", "util", "util/types", "v8", "vm", "wasi", "worker_threads", "zlib",
	"node:sea", "node:sqlite", "node:test", "node:test/reporters",
];

const builtinIds = new Set(builtinModules);

/** Whether `id` names a built-in module (`fs`, `node:fs`, `node:test`, `bun`, `bun:ffi`, but not `test`). */
export function isBuiltin(id: string): boolean {
	if (typeof id !== "string") return false;
	if (id === "bun") return true;
	if (id.startsWith("bun:")) return natives.has(id);
	if (id.startsWith("node:")) {
		const bare = id.slice(5);
		return builtinIds.has(bare) || builtinIds.has(id);
	}
	return builtinIds.has(id);
}

/** The exports of built-in Node module `id` (without `node:`). */
function loadBuiltin(id: string): Dynamic {
	if (!natives.has(`node:${id}`)) {
		throw codedError("ERR_UNKNOWN_BUILTIN_MODULE", `No such built-in module: node:${id}`);
	}
	return natives.builtin(`node:${id}`);
}

/** The module whose file `Module#load` is running, until the file's prologue claims it. */
let pending: Module | undefined;
/** The main module (`require.main`). */
let mainModule: Module | undefined;

/** The module mocks of `bun:test` (`mock.module`): what `require(request)` from the file `from`
 * gets, and what `require.resolve` gives, for a mocked request; `undefined` otherwise. */
interface ModuleMocks {
	load(request: string, from: string | undefined): Dynamic;
	resolve(request: string, from: string | undefined): string | undefined;
}

let moduleMocks: ModuleMocks | undefined;

/** Installs the module mocks `require` consults before it resolves a request. */
export function setModuleMocks(mocks: ModuleMocks): void {
	moduleMocks = mocks;
}

/** The text of `file`, without newline translation. */
function readText(file: string): string {
	const handle = builtins.open(file, "r", -1, "utf-8", "replace", "");
	try {
		return handle.read();
	} finally {
		handle.close();
	}
}

/** The node_modules folders searched from directory `from`, innermost first. */
function nodeModulePaths(from: string): string[] {
	const parts = os.path.abspath(from).split("/");
	const paths: string[] = [];
	for (let end = parts.length; end > 0; end--) {
		if (parts[end - 1] === "node_modules") continue;
		const dir = parts.slice(0, end).join("/");
		paths.push(`${dir}/node_modules`);
	}
	return paths;
}

/** Bun's `ResolveMessage` for a `require` of `request` from `parent` that did not resolve. */
function notFound(request: string, parent: Module | null | undefined): Error {
	const stack: string[] = [];
	for (let module = parent; module; module = module.parent) stack.push(module.filename ?? module.id);
	const referrer = parent?.filename ?? stack[0] ?? "";
	// The native throws the message; `internal:resolve-message` loads only when one is needed.
	return natives.notFound(request, referrer, stack);
}

function isRelative(request: string): boolean {
	return (
		request === "." ||
		request === ".." ||
		request.startsWith("./") ||
		request.startsWith("../") ||
		request.startsWith("/")
	);
}

/** The `require` function of `module`. */
function makeRequire(module: Module): Dynamic {
	const require: Dynamic = function require(id: string): Dynamic {
		return module.require(id);
	};
	const resolve: Dynamic = function resolve(request: string): string {
		validateString(request, "request");
		return Module._resolveFilename(request, module);
	};
	resolve.paths = function paths(request: string): string[] | null {
		validateString(request, "request");
		if (isBuiltin(request)) return null;
		if (isRelative(request)) return [module.path];
		return module.paths;
	};
	require.resolve = resolve;
	require.main = mainModule;
	require.cache = Module._cache;
	require.extensions = Module._extensions;
	return require;
}

/** Loads the file `filename` (resolved and canonical) through the cache. */
function loadFile(filename: string, parent: Module | null | undefined): Dynamic {
	const cached: Module | undefined = Module._cache[filename];
	if (cached !== undefined) {
		if (parent && !parent.children.includes(cached)) parent.children.push(cached);
		return cached.exports;
	}
	const module = new Module(filename, parent);
	Module._cache[filename] = module;
	let threw = true;
	try {
		module.load(filename);
		threw = false;
	} finally {
		if (threw) {
			delete Module._cache[filename];
			if (parent) {
				const index = parent.children.indexOf(module);
				if (index !== -1) parent.children.splice(index, 1);
			}
		}
	}
	return module.exports;
}

export class Module {
	static _cache: Dynamic = Object.create(null);
	static _extensions: Dynamic = Object.create(null);
	static builtinModules: string[] = builtinModules;
	static isBuiltin = isBuiltin;

	id: string;
	path: string;
	exports: Dynamic;
	filename: string | null;
	loaded: boolean;
	children: Module[];
	paths: string[];
	parent: Module | null | undefined;

	constructor(id = "", parent?: Module | null) {
		this.id = id;
		this.path = os.path.dirname(id);
		this.exports = {};
		this.filename = null;
		this.loaded = false;
		this.children = [];
		this.paths = [];
		this.parent = parent;
		if (parent) parent.children.push(this);
	}

	/** `require(id)` relative to this module. */
	require(id: string): Dynamic {
		validateString(id, "id");
		if (id === "") {
			throw codedError("ERR_INVALID_ARG_VALUE", "The argument 'id' must be a non-empty string. Received ''", TypeError);
		}
		return Module._load(id, this);
	}

	/** Evaluates `filename` into this module. */
	load(filename: string): void {
		this.filename = filename;
		this.paths = nodeModulePaths(os.path.dirname(filename));
		const loader: string = natives.loader(filename);
		if (loader === "jsonc" || loader === "toml" || loader === "text" || loader === "file") {
			this.exports = natives.loadData(filename, loader);
		} else if (loader === "json") {
			const text = readText(filename);
			try {
				this.exports = JSON.parse(text.charCodeAt(0) === 0xfeff ? text.slice(1) : text);
			} catch (err) {
				(err as Dynamic).message = `${filename}: ${(err as Dynamic).message}`;
				throw err;
			}
		} else if (filename.endsWith(".node")) {
			dlopen(this, filename);
		} else {
			const previous = pending;
			pending = this;
			try {
				const namespace = natives.run(filename);
				if (namespace !== undefined) this.exports = namespace;
			} finally {
				pending = previous;
			}
		}
		this.loaded = true;
	}

	/** `require(request)` from `parent`: a built-in module's or a file's exports. */
	static _load(request: string, parent?: Module | null): Dynamic {
		const mocked = moduleMocks?.load(request, parent?.filename ?? undefined);
		if (mocked !== undefined) return mocked;
		if (request.startsWith("node:")) return loadBuiltin(request.slice(5));
		if (request.startsWith("bun:") && natives.has(request)) return natives.builtin(request);
		// `require("bun")` is the `Bun` global, as `import … from "bun"` is.
		if (request === "bun") return (globalThis as Dynamic).Bun;
		if (isBuiltin(request)) return loadBuiltin(request);
		const filename = Module._resolveFilename(request, parent);
		// A builtin Bun resolves a package name to (`bun`, `ws`, `ffi`, `@jest/globals`).
		if (!filename.startsWith("/")) return natives.builtin(filename);
		return loadFile(filename, parent);
	}

	/** The canonical file `request` names from `parent`, or the id of a built-in module. */
	static _resolveFilename(request: string, parent?: Module | null): string {
		const mocked = moduleMocks?.resolve(request, parent?.filename ?? undefined);
		if (mocked !== undefined) return mocked;
		if (request.startsWith("node:")) {
			if (!natives.has(request)) {
				throw codedError("ERR_UNKNOWN_BUILTIN_MODULE", `No such built-in module: ${request}`);
			}
			return request;
		}
		if (isBuiltin(request)) return request;
		const parentDir = parent?.filename ? os.path.dirname(parent.filename) : os.path.abspath(".");
		const found: string | null = natives.resolve(request, parentDir, true);
		if (found === null) throw notFound(request, parent);
		return found;
	}

	static _nodeModulePaths(from: string): string[] {
		return nodeModulePaths(from);
	}

	/** A `require` resolving relative to the file `filename` (a path or `file:` URL). */
	static createRequire(filename: string | URL): Dynamic {
		let path = typeof filename === "string" ? filename : String((filename as Dynamic)?.href ?? "");
		if (path.startsWith("file://")) path = decodeURIComponent(path.slice(7));
		if (!path.startsWith("/")) {
			throw codedError(
				"ERR_INVALID_ARG_VALUE",
				`The argument 'filename' must be a file URL object, file URL string, or absolute path string. Received ${JSON.stringify(filename)}`,
				TypeError,
			);
		}
		const module = new Module(path, null);
		module.filename = path;
		module.paths = nodeModulePaths(path.endsWith("/") ? path : os.path.dirname(path));
		return makeRequire(module);
	}
}

(Module as Dynamic).Module = Module;

export const createRequire = Module.createRequire;

/**
 * The wrapper bindings of the CommonJS file `filename` whose code is starting:
 * `[exports, require, module, __filename, __dirname]`. The module is the one `Module#load`
 * is evaluating, else a new main module (`isMain`) or a new module of its own, cached
 * under its canonical path.
 */
export function wrapperArgs(filename: string, isMain: boolean): Dynamic[] {
	let module = pending;
	pending = undefined;
	if (module === undefined) {
		const resolved = os.path.realpath(os.path.abspath(filename));
		module = new Module(isMain ? "." : resolved, null);
		module.filename = resolved;
		module.path = os.path.dirname(resolved);
		module.paths = nodeModulePaths(module.path);
		Module._cache[resolved] = module;
		if (isMain) {
			mainModule = module;
			const proc = (globalThis as Dynamic).process;
			if (proc !== undefined) proc.mainModule = module;
		}
	}
	const file = module.filename ?? filename;
	return [module.exports, makeRequire(module), module, file, os.path.dirname(file)];
}

/** `module.exports` of the CommonJS file `filename`, for an `import` of it. */
export function importCommonJS(filename: string): Dynamic {
	return loadFile(os.path.realpath(os.path.abspath(filename)), null);
}

export default { Module, builtinModules, isBuiltin, createRequire, wrapperArgs, importCommonJS };
