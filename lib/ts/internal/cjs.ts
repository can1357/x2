// internal:cjs — Node's CommonJS loader (lib/internal/modules/cjs/loader.js) with Bun's
// resolution and loaders: `Module`, `require` and its cache, data files (`.json`, `.jsonc`,
// `.toml`, `.txt` and `bunfig.toml` `[loader]` mappings), `require` of ES modules (their
// namespace) and x2's Python modules.
//
// A CommonJS file's code binds its wrapper names itself: its prologue calls `wrapperArgs`
// (crates/vm/src/js_runtime/commonjs.rs). Everything else reaches the VM through the
// `internal:modules` natives. Requests resolve through the VM's shared resolver
// (`resolveRequire(request, referrer, load)`, crates/vm/src/js_runtime/loader.rs: runtime plugin
// hooks, then crates/vm/src/js_runtime/resolve.rs for builtins and Bun's
// npm aliases, `py:` names, `tsconfig.json` `paths`/`baseUrl`, files, `node_modules` and
// package `exports`/`imports` under the `require` conditions). A file loads as its Bun
// loader (`loader(filename)`) says: `run(filename)` runs a CommonJS file, whose prologue
// claims `pending`, or imports an ES module or Python file and returns its namespace;
// `loadData(filename, loader)` is a data file's value; `napi` addons load through
// `process.dlopen` (`internal:napi`). Any other resolved name is `builtin(name)`: a builtin
// or library module's exports (`node:fs`, `bun:ffi`), or a Python module (`py:os`).
//
// `require` and `require.resolve` consult the module mocks of `bun:test` (`setModuleMocks`)
// before resolving a request.
//
// Not supported: `NODE_PATH` and the global folders.

import * as os from "py:os";
import * as natives from "internal:modules";
import { codedError } from "internal:errors";
import { dlopen } from "internal:napi";
import { validateString } from "internal:validators";

/** A JS or Python value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

/** Bun's builtin module names (`require("module").builtinModules`). */
export const builtinModules: string[] = natives.builtinModules();

/** Whether `id` names a builtin module as Bun's `isBuiltin` decides (`fs`, `node:fs`,
 * `node:test`, `bun`, `bun:ffi`, `ws`, but not `test`). */
export function isBuiltin(id: string): boolean {
	return typeof id === "string" && natives.isBuiltin(id);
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

/** Resolve from the importing module; a loading request can also return `[exports]` when
 * supplied by a runtime plugin. `require.resolve` never runs a loader. */
function resolveRequest(request: string, parent: Module | null | undefined, load: boolean): string | [Dynamic] {
	const found: string | [Dynamic] | null = natives.resolveRequire(request, parent?.filename ?? "", load);
	if (found === null) throw notFound(request, parent);
	return found;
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

	/** Evaluates `filename` into this module, as its Bun loader says. */
	load(filename: string): void {
		this.filename = filename;
		this.paths = nodeModulePaths(os.path.dirname(filename));
		const loader: string = natives.loader(filename);
		if (loader === "napi") {
			dlopen(this, filename);
		} else if (loader !== "js" && loader !== "python") {
			this.exports = natives.loadData(filename, loader);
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

	/** `require(request)` from `parent`: a file's exports, a builtin or library module's
	 * (`natives.builtin`), or a Python module's for a `py:` name. */
	static _load(request: string, parent?: Module | null): Dynamic {
		const mocked = moduleMocks?.load(request, parent?.filename ?? undefined);
		if (mocked !== undefined) return mocked;
		const found = resolveRequest(request, parent, true);
		if (typeof found !== "string") return found[0];
		if (found.startsWith("/")) return loadFile(found, parent);
		// `require("bun")` is the `Bun` global, as `import … from "bun"` is.
		if (found === "bun") return (globalThis as Dynamic).Bun;
		return natives.builtin(found);
	}

	/** The canonical file `request` names from `parent`, a `py:` module name, or, for a
	 * builtin, `request` itself (`require.resolve("sys")` is `"sys"`, as in Bun). */
	static _resolveFilename(request: string, parent?: Module | null): string {
		const mocked = moduleMocks?.resolve(request, parent?.filename ?? undefined);
		if (mocked !== undefined) return mocked;
		const found = resolveRequest(request, parent, false);
		return typeof found === "string" ? found : found[0];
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
		return requireFromModule(path);
	}
}

(Module as Dynamic).Module = Module;

export const createRequire = Module.createRequire;

/** Internal entry for import.meta.require: the VM has already validated the module ID,
 * which can name a plugin namespace rather than a path. */
export function requireFromModule(path: string): Dynamic {
	const module = new Module(path, null);
	module.filename = path;
	module.paths = nodeModulePaths(path.endsWith("/") ? path : os.path.dirname(path));
	return makeRequire(module);
}

/** Run plugin-generated CommonJS with the ordinary wrapper bindings. The native plugin
 * registry owns this module's cache, including its partially initialized exports. */
export function runPluginCommonJS(id: string, run: (module: Module) => void): void {
	const module = new Module(id, null);
	module.filename = id;
	module.paths = nodeModulePaths(module.path);
	const previous = pending;
	pending = module;
	try {
		run(module);
		module.loaded = true;
	} finally {
		pending = previous;
	}
}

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
