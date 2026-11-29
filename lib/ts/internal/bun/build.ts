import { statSync } from "node:fs";
import { resolve } from "node:path";
import { invalidArguments, invalidArgValue } from "internal:bun/errors";
import { builtin } from "internal:modules";
import type * as BuildLink from "internal:bun/build-link";
import type { BuildArtifact, BuildMessage, Loader } from "internal:bun/build-artifact";
import type { ResolveMessage } from "internal:resolve-message";
import { isBuildLoader } from "internal:bun/build-artifact";
import type * as PluginHost from "internal:bun/build-plugins";
import type { BuildPlugin, BuildPlugins } from "internal:bun/build-plugins";
import type * as Compiler from "internal:bun/build-compile";

export { BuildMessage } from "internal:bun/build-artifact";
export type { BuildArtifact } from "internal:bun/build-artifact";

export type BuildSource = string | Blob | ArrayBuffer | ArrayBufferView;
export type Target = "browser" | "node" | "bun";
export type Format = "esm" | "cjs" | "iife";
export type SourceMap = "none" | "inline" | "external" | "linked";

export interface BuildConfig {
	entrypoints: string[];
	files?: Record<string, BuildSource>;
	outdir?: string;
	root?: string;
	target?: Target;
	format?: Format;
	naming?: string | { entry?: string; chunk?: string; asset?: string };
	loader?: Record<string, Loader>;
	external?: string[];
	packages?: "bundle" | "external";
	sourcemap?: SourceMap | boolean;
	banner?: string;
	footer?: string;
	publicPath?: string;
	define?: Record<string, string>;
	env?: string;
	throw?: boolean;
	metafile?: boolean;
	deprecatedNamespaceObjectSetters?: boolean;
	allowUnresolved?: string[];
	jsx?: { runtime?: "automatic" | "classic"; factory?: string; fragment?: string; importSource?: string; development?: boolean; sideEffects?: boolean };
	splitting?: boolean;
	splitRequire?: boolean;
	minChunkSize?: number;
	modulePreload?: boolean;
	compile?: boolean | string | object;
	bytecode?: boolean;
	bytecodeDepth?: number;
	optimize?: { bytecode?: boolean };
	check?: boolean;
	conditions?: string | string[];
	plugins?: readonly BuildPlugin[];
	minify?: boolean | { whitespace?: boolean; syntax?: boolean; identifiers?: boolean; keepNames?: boolean };
	treeShaking?: boolean;
	ignoreDCEAnnotations?: boolean;
	emitDCEAnnotations?: boolean;
	drop?: string[];
	features?: string[];
	optimizeImports?: string[];
	tsconfig?: string;
	reactFastRefresh?: boolean;
	reactCompiler?: boolean;
	reactCompilerOutputMode?: "ssr" | "client";
}

export interface ImportMeta {
	path: string;
	kind: string;
	external?: boolean;
	original?: string;
}

export interface BuildMetafile {
	inputs: Record<string, { bytes: number; imports: ImportMeta[]; format?: "cjs" | "esm" }>;
	outputs: Record<string, {
		bytes: number;
		inputs: Record<string, { bytesInOutput: number }>;
		imports: ImportMeta[];
		exports: string[];
		entryPoint?: string;
	}>;
}

export interface BuildOutput {
	outputs: BuildArtifact[];
	success: boolean;
	logs: (BuildMessage | ResolveMessage)[];
	metafile?: BuildMetafile;
}

export interface Options extends BuildConfig {
	target: Target;
	format: Format;
	sourcemap: SourceMap;
	external: string[];
	allowUnresolved: string[];
	conditionList: string;
	entryName: string;
	chunkName: string;
	assetName: string;
}

let linker: typeof BuildLink | undefined;
let pluginHost: typeof PluginHost | undefined;
let compiler: typeof Compiler | undefined;

function stringArray(value: unknown): value is string[] {
	return Array.isArray(value) && value.every((entry) => typeof entry === "string");
}

function unsupported(option: string): never {
	throw invalidArgValue(`Bun.build option ${option} is not supported by the JavaScript linker`);
}

/** Validate on the caller's stack, as Bun does even with throw: false. */
export function build(config: BuildConfig): Promise<BuildOutput> {
	if (typeof config !== "object" || config === null) throw invalidArguments("Expected a config object to be passed to Bun.build");
	const hooks = config.plugins == null ? undefined : (pluginHost ??= builtin("internal:bun/build-plugins")).createBuildPlugins(config);
	return hooks instanceof Promise ? hooks.then((plugins) => configuredBuild(config, plugins)) : configuredBuild(config, hooks);
}

function configuredBuild(config: BuildConfig, plugins?: BuildPlugins): Promise<BuildOutput> {
	if (!stringArray(config.entrypoints) || config.entrypoints.length === 0) {
		throw invalidArguments("Expected entrypoints to be an array of strings");
	}
	if (config.compile) (compiler ??= builtin("internal:bun/build-compile")).validateCompile(config);
	const target = config.compile ? "bun" : config.target ?? "browser";
	if (target !== "browser" && target !== "node" && target !== "bun") throw invalidArguments("Invalid target");
	const format = config.format ?? "esm";
	if (format !== "esm" && format !== "cjs" && format !== "iife") throw invalidArguments("Invalid format");
	const mode = config.sourcemap ?? "none";
	const sourcemap = mode === true ? (config.outdir ? "linked" : "inline") : mode === false ? "none" : mode;
	if (sourcemap !== "none" && sourcemap !== "inline" && sourcemap !== "external" && sourcemap !== "linked") {
		throw invalidArguments("Invalid sourcemap");
	}
	if (sourcemap === "linked" && !config.outdir) throw invalidArguments("Cannot use linked sourcemap without outdir");
	for (const value of [config.outdir, config.root, config.banner, config.footer, config.publicPath]) {
		if (value !== undefined && typeof value !== "string") throw invalidArguments("Expected string option in Bun.build");
	}
	if (config.root !== undefined && !statSync(resolve(config.root), { throwIfNoEntry: false })?.isDirectory()) {
		throw new Error(`ENOENT: failed to open root directory: ${config.root}`);
	}
	if (config.packages !== undefined && config.packages !== "bundle" && config.packages !== "external") {
		throw invalidArguments("Invalid packages option");
	}
	const external = config.external ?? [];
	const allowUnresolved = config.allowUnresolved ?? ["*"];
	if (!stringArray(external)) throw invalidArguments("Expected external to be an array of strings");
	if (!stringArray(allowUnresolved)) throw invalidArguments("Expected allowUnresolved to be an array of strings");
	if (config.naming !== undefined && (typeof config.naming !== "object" || config.naming === null) && typeof config.naming !== "string") {
		throw invalidArguments("Expected naming to be a string or object");
	}
	const entryName = (typeof config.naming === "string" ? config.naming : config.naming?.entry) ?? "[dir]/[name].[ext]";
	const assetName = (typeof config.naming === "object" ? config.naming.asset : undefined) ?? "[name]-[hash].[ext]";
	const chunkName = (typeof config.naming === "object" ? config.naming.chunk : undefined) ?? "chunk-[hash].[ext]";
	if ([entryName, chunkName, assetName].some((name) => typeof name !== "string")) throw invalidArguments("Expected a naming template to be a string");
	for (const loader in config.loader) {
		if (Object.hasOwn(config.loader!, loader) && loader && (!loader.startsWith(".") || !isBuildLoader(config.loader[loader]))) {
			throw invalidArguments(`Invalid loader for ${loader}`);
		}
	}
	for (const name in config.define) {
		if (Object.hasOwn(config.define!, name) && typeof config.define[name] !== "string") {
			throw invalidArguments(`Expected define value for ${name} to be a string`);
		}
	}
	if (config.env !== undefined && (typeof config.env !== "string" ||
		(config.env !== "inline" && config.env !== "disable" && !config.env.endsWith("*")))) throw invalidArguments("Invalid env option");
	if (config.bytecodeDepth !== undefined && (!Number.isInteger(config.bytecodeDepth) || config.bytecodeDepth < 0)) {
		throw invalidArguments("bytecodeDepth must be a non-negative integer");
	}
	if (config.bytecode) unsupported("bytecode");
	if (config.check) unsupported("check");
	if (config.minChunkSize && !config.splitting) throw invalidArguments("minChunkSize requires splitting: true");
	if (config.minChunkSize !== undefined && (!Number.isSafeInteger(config.minChunkSize) || config.minChunkSize < 0)) {
		throw invalidArguments("minChunkSize must be a non-negative integer");
	}
	if (config.minify !== undefined && typeof config.minify !== "boolean" && (!config.minify || typeof config.minify !== "object")) {
		throw invalidArguments("Expected minify to be a boolean or object");
	}
	const conditions = config.conditions ?? [];
	if (typeof conditions !== "string" && !stringArray(conditions)) throw invalidArguments("Invalid conditions");
	const conditionList = typeof conditions === "string" ? conditions : conditions.join("\0");
	if (config.drop?.length) unsupported("drop");
	if (config.features?.length) unsupported("features");
	if (config.optimizeImports?.length) unsupported("optimizeImports");
	if (config.tsconfig) unsupported("tsconfig");
	if (config.emitDCEAnnotations) unsupported("emitDCEAnnotations");
	if (config.ignoreDCEAnnotations) unsupported("ignoreDCEAnnotations");
	if (config.jsx?.sideEffects !== undefined) unsupported("jsx.sideEffects");
	if (config.reactFastRefresh) unsupported("reactFastRefresh");
	if (config.reactCompiler) unsupported("reactCompiler");
	const { bundle } = linker ??= builtin("internal:bun/build-link");
	return bundle({ ...config, target, format, sourcemap, external, allowUnresolved, conditionList, entryName, assetName, chunkName }, plugins);
}
