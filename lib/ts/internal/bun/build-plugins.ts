// JS build plugin contract, modeled on Bun v1.4.4's BundlerPlugin.ts. Unlike
// Bun.plugin, these registrations belong to a single invocation of Bun.build.
import { dirname, isAbsolute } from "node:path";
import { waitForPromise } from "internal:bun-test-native";
import { invalidArguments, invalidArgumentTypeValue } from "internal:bun/errors";
import { codedError } from "internal:errors";
import type { BuildConfig, BuildOutput, Target } from "internal:bun/build";
import { isBuildLoader, type Loader } from "internal:bun/build-artifact";

export interface BuildPlugin {
	name: string;
	target?: Target;
	setup(builder: PluginBuilder): void | Promise<void>;
}

export type PluginConstraints = { filter: RegExp; namespace?: string };
export type OnResolveArgs = { path: string; namespace: string; importer: string; kind: string; resolveDir?: string };
export type OnLoadArgs = { path: string; namespace: string; loader: Loader; side: "client" | "server"; defer(): Promise<void> };
export type OnResolveResult = { path: string; namespace?: string; external?: boolean };
export type OnLoadResult = { contents: string | ArrayBufferView; loader?: Loader } | { exports: Record<string, unknown>; loader: "object" };
type MaybePromise<T> = T | Promise<T>;
type OnResolve = (args: OnResolveArgs) => MaybePromise<OnResolveResult | null | void>;
type OnLoad = (args: OnLoadArgs) => MaybePromise<OnLoadResult | null | void>;
type OnEnd = (result: BuildOutput) => MaybePromise<void>;
type OnStart = () => MaybePromise<void>;
type InitialOptions = Omit<BuildConfig, "minify"> & {
	bundle: true; entryPoints: string[]; minify: boolean;
	minifyIdentifiers?: boolean; minifyWhitespace?: boolean; minifySyntax?: boolean; outbase?: string; platform?: string;
};
export interface PluginBuilder {
	config: BuildConfig;
	initialOptions: InitialOptions;
	esbuild: object;
	onResolve(constraints: PluginConstraints, callback: OnResolve): this;
	onLoad(constraints: PluginConstraints, callback: OnLoad): this;
	onStart(callback: OnStart): this;
	onEnd(callback: OnEnd): this;
	onBeforeParse(constraints: PluginConstraints, callback: { napiModule: unknown; symbol: string; external?: unknown }): this;
	onDispose(callback: () => void): never;
	resolve(...args: unknown[]): never;
	module(...args: unknown[]): never;
	addPreload(...args: unknown[]): never;
}

type Resolved = Required<OnResolveResult>;
type Loaded = { contents: string | ArrayBufferView; loader: Loader };
type Hooks<F> = Map<string, [RegExp, F][]>;

function object(value: unknown): value is Record<string, unknown> {
	return value !== null && (typeof value === "object" || typeof value === "function");
}

function register<F>(hooks: Hooks<F>, constraints: PluginConstraints, callback: F) {
	if (!object(constraints)) throw new TypeError('Expected an object with "filter" RegExp');
	if (typeof callback !== "function") throw new TypeError("lmao callback must be a function");
	const filter = constraints.filter;
	if (!filter) throw new TypeError('Expected an object with "filter" RegExp');
	if (!(filter instanceof RegExp)) throw new TypeError("filter must be a RegExp");
	const namespace = constraints.namespace || "file";
	if (typeof namespace !== "string") throw new TypeError("namespace must be a string");
	if (!/^[/\$a-zA-Z0-9_\\-]+$/.test(namespace)) throw new TypeError("namespace can only contain $a-zA-Z0-9_\\-");
	let group = hooks.get(namespace);
	if (!group) hooks.set(namespace, group = []);
	group.push([filter, callback]);
}

function matches(filter: RegExp, path: string) {
	if (filter.global || filter.sticky) filter.lastIndex = 0;
	return filter.test(path);
}

function initialOptions(config: BuildConfig & { entryPoints?: string[] }): InitialOptions {
	const minify = config.minify;
	const flags = typeof minify === "object" ? minify : undefined;
	return {
		...config, bundle: true, entryPoints: config.entrypoints ?? config.entryPoints ?? [],
		minify: minify === true, minifyIdentifiers: minify === true || flags?.identifiers,
		minifyWhitespace: minify === true || flags?.whitespace, minifySyntax: minify === true || flags?.syntax,
		outbase: config.root, platform: config.target === "bun" ? "node" : config.target,
	};
}

// Bun runs setup (including asynchronous setup) on the caller's stack. The
// native nested event loop can be unavailable in an already running Python
// loop; in that case resume the same setup sequence when the promise settles.
function settle(promise: Promise<unknown>): Promise<unknown> | undefined {
	// The nested loop can run an unhandled-rejection checkpoint before it
	// returns the rejection to this caller.
	Promise.prototype.then.call(promise, undefined, () => undefined);
	const [state, value] = waitForPromise(promise);
	if (state === 2) throw value;
	if (state === 0) return promise;
}

export class BuildPlugins {
	private readonly resolvers: Hooks<OnResolve> = new Map();
	private readonly loaders: Hooks<OnLoad> = new Map();
	private readonly ends: OnEnd[] = [];
	private side: "server" | "client" = "client";

	setup(config: BuildConfig, plugins: readonly unknown[]): MaybePromise<BuildPlugins> {
		const self = this;
		let starts: Promise<unknown>[] | undefined;
		const count = plugins.length;
		function run(index: number): MaybePromise<BuildPlugins> {
			for (; index < count; index++) {
				const plugin = plugins[index];
				if (!object(plugin)) throw invalidArguments("Expected plugin to be an object");
				const name = plugin.name;
				if (name == null) throw invalidArguments("Expected plugin to have a name");
				if (typeof name !== "string") throw invalidArguments(`The "name" property must be of type string, got ${Array.isArray(name) ? "array" : typeof name}`);
				if (!name.length) throw invalidArguments("Expected plugin to have a non-empty name");
				const setup = plugin.setup;
				if (setup == null) throw invalidArguments("Expected plugin to have a setup() function");
				if (typeof setup !== "function") throw invalidArguments("setup must be a function");
				const builder: PluginBuilder = {
					config, initialOptions: initialOptions(config), esbuild: {},
					onResolve(options, callback) { register(self.resolvers, options, callback); return this; },
					onLoad(options, callback) { register(self.loaders, options, callback); return this; },
					onStart(callback) {
						if (typeof callback !== "function") throw new TypeError("callback must be a function");
						const value = callback();
						if (value instanceof Promise) {
							// A start may reject while another plugin is still setting up.
							value.catch(() => undefined);
							(starts ??= []).push(value);
						}
						return this;
					},
					onEnd(callback) {
						if (typeof callback !== "function") throw invalidArgumentTypeValue("callback", "function", callback);
						self.ends.push(callback);
						return this;
					},
					onBeforeParse(options, { napiModule, symbol }) {
						if (!object(options)) throw new TypeError('Expected an object with "filter" RegExp');
						if (!object(napiModule) || !napiModule.$napiDlopenHandle) {
							throw new TypeError("onBeforeParse `napiModule` must be a Napi module which exports the `BUN_PLUGIN_NAME` symbol.");
						}
						if (typeof symbol !== "string") throw new TypeError("onBeforeParse `symbol` must be a string");
						throw new TypeError("Native onBeforeParse plugins are not supported by the JavaScript linker");
					},
					module() { throw new TypeError("module() is not supported in Bun.build() yet. Only via Bun.plugin() at runtime"); },
					addPreload() { throw new TypeError("addPreload() is not supported in Bun.build() yet."); },
					resolve() { throw new TypeError("build.resolve() is not implemented yet. See https://github.com/oven-sh/bun/issues/2771"); },
					onDispose() { throw new TypeError("On-dispose callbacks is not implemented yet. See https://github.com/oven-sh/bun/issues/2771"); },
				};
				const result = setup(builder);
				if (result instanceof Promise) {
					const pending = settle(result);
					if (pending) return pending.then(() => run(index + 1));
				}
			}
			const finish = () => {
				self.side = config.target === "bun" || config.target === "node" ? "server" : "client";
				return self;
			};
			if (starts) {
				const pending = settle(Promise.all(starts));
				if (pending) return pending.then(finish);
			}
			return finish();
		}
		return run(0);
	}

	async resolve(path: string, importer: string, namespace: string, kind: string): Promise<Resolved | undefined> {
		const group = this.resolvers.get(namespace);
		if (!group) return;
		for (const [filter, callback] of group) {
			if (!matches(filter, path)) continue;
			let result = callback({ path, importer, namespace, kind, resolveDir: namespace === "file" ? dirname(importer) : undefined });
			if (result instanceof Promise) result = await result;
			if (!object(result)) continue;
			const { path: target, namespace: dest, external } = result;
			if (target !== undefined && typeof target !== "string") throw new TypeError("onResolve plugins 'path' field must be a string if provided");
			if (dest !== undefined && typeof dest !== "string") throw new TypeError("onResolve plugins 'namespace' field must be a string if provided");
			if (!target) continue;
			if (external != null && typeof external !== "boolean") throw new TypeError('onResolve plugins "external" field must be boolean or unspecified');
			const targetNamespace = dest || namespace;
			if (!external) {
				if (targetNamespace === "file") {
					if (!isAbsolute(target) || target.includes("..")) throw new TypeError('onResolve plugin "path" must be absolute when the namespace is "file"');
				} else {
					if (targetNamespace === "dataurl" && !target.startsWith("data:")) throw new TypeError('onResolve plugin "path" must start with "data:" when the namespace is "dataurl"');
					if (!this.loaders.has(targetNamespace)) throw new TypeError(`Expected onLoad plugin for namespace ${targetNamespace} to exist`);
				}
			}
			return { path: target, namespace: targetNamespace, external: external === true };
		}
	}

	async load(path: string, namespace: string, defaultLoader: Loader, defer?: () => Promise<void>): Promise<Loaded | undefined> {
		const group = this.loaders.get(namespace);
		if (!group) return;
		let active = true;
		let deferred = false;
		function yieldToGraph(): Promise<void> {
			if (!active) throw codedError("ERR_INVALID_STATE", "Cannot defer after an onLoad plugin has finished");
			if (deferred) throw new Error("Can't call .defer() more than once within an onLoad plugin");
			if (!defer) throw codedError("ERR_INVALID_STATE", "No active build scheduler");
			deferred = true;
			return defer();
		}
		try {
			for (const [filter, callback] of group) {
				if (!matches(filter, path)) continue;
				let result = callback({ path, namespace, loader: defaultLoader, side: this.side, defer: yieldToGraph });
				if (result instanceof Promise) result = await result;
				if (!object(result)) continue;
				let contents: unknown = result.contents;
				let loader = result.loader === undefined ? defaultLoader : result.loader;
				if (loader === "object") {
					if (!("exports" in result)) throw new TypeError('onLoad plugin returning loader: "object" must have "exports" property');
					try { contents = JSON.stringify(result.exports); }
					catch (error) { throw new TypeError(`When using Bun.build, onLoad plugin must return a JSON-serializable object: ${error}`); }
					loader = "json";
				}
				if (typeof contents !== "string" && (!ArrayBuffer.isView(contents) || contents instanceof DataView)) {
					throw new TypeError('onLoad plugins must return an object with "contents" as a string or Uint8Array');
				}
				if (typeof loader !== "string") throw new TypeError('onLoad plugins must return an object with "loader" as a string');
				if (!isBuildLoader(loader)) throw new TypeError(`Loader ${loader} is not supported.`);
				return { contents, loader };
			}
		} finally { active = false; }
	}

	async end(result: BuildOutput): Promise<void> {
		let pending: Promise<unknown>[] | undefined;
		for (const callback of this.ends) {
			try {
				const value = callback(result);
				if (value instanceof Promise) (pending ??= []).push(value);
			} catch (error) { (pending ??= []).push(Promise.reject(error)); }
		}
		if (pending) await Promise.all(pending);
	}
}

export function createBuildPlugins(config: BuildConfig): MaybePromise<BuildPlugins> | undefined {
	const plugins = config.plugins;
	if (plugins == null) return;
	if (!Array.isArray(plugins)) throw invalidArguments("plugins must be an array");
	if (plugins.length) return new BuildPlugins().setup(config, plugins);
}
