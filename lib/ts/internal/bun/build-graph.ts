import { Buffer } from "node:buffer";
import { readFileSync } from "node:fs";
import { dirname, extname, isAbsolute, relative, resolve } from "node:path";
import process from "node:process";
import { fileURLToPath } from "node:url";
import { blobBytes, blobInternal } from "internal:blob";
import { parseJSONC } from "internal:modules";
import { prepareBundle, resolveBuild } from "internal:transpiler";
import { create as resolveMessage } from "internal:resolve-message";
import type { DiagnosticPosition } from "internal:resolve-message";
import { artifact, diagnostic } from "internal:bun/build-artifact";
import type { BuildArtifact, Loader } from "internal:bun/build-artifact";
import type { BuildOutput, BuildSource, ImportMeta, Options } from "internal:bun/build";
import type { BuildPlugins } from "internal:bun/build-plugins";
import { TOML } from "internal:bun/toml";
import { YAML } from "internal:bun/yaml";
import { mimeTypeOfFileName } from "internal:mime-types";
import { parseWeb, type WebDocument } from "internal:bun/build-web";
import { digest, hashLength, pathOf } from "internal:bun/build-output";

type Specifier = [binding: number, imported: string | null];
type Dependency = [path: string, loader: string | null, line: number, column: number, bindings: Specifier[]];
/** Local or forwarded named export; a null name represents a star export. */
export type Export = [name: string | null, id: number, origin?: string | null];
/** One mapped JS statement, with relocations for bindings and literal module requests. */
export type Code = [line: number, ...(string | number | [request: number, whole: boolean])[]];
type Request = [kind: string, name: string | null, line: number, column: number];
type Parsed = {
	dependencies: Dependency[]; exports: Export[]; code: Code[]; names: [number, string][];
	pure?: [row: number, binding: number][];
	requests: Request[]; async: boolean; requires: boolean; meta: boolean; cjs: boolean; shebang: string | null;
};
type ParseError = { error: string; line: number; column: number };
/** Resolved import edge; chunk is assigned only after graph discovery. */
export type Link = { path: string; attrs: string; external: boolean; node?: Module; chunk?: Module };
/** One parsed input in a build, keyed by namespace, path and loader. */
export type Module = {
	id: number; path: string; text: string; size: number; loader: Loader;
	parsed: Parsed; links: Link[]; imports: ImportMeta[]; importsById: Map<number, [Link, string | null]>;
	direct: Map<string, Export>; stars: Link[]; asset?: BuildArtifact;
	namespace: string; requests: (Link | undefined)[]; web?: WebDocument; webLinks: Link[]; url?: string;
};

type Definition = { name: string; code: string; shared: boolean };
const encoder = new TextEncoder();
const decoder = new TextDecoder();
const extensions = [".tsx", ".jsx", ".mts", ".ts", ".mjs", ".js", ".cts", ".cjs", ".json"];
const defaults: Record<string, Loader> = {
	".js": "jsx", ".jsx": "jsx", ".mjs": "js", ".cjs": "js", ".ts": "ts", ".tsx": "tsx", ".mts": "ts", ".cts": "ts",
	".json": "json", ".jsonc": "jsonc", ".toml": "toml", ".yaml": "yaml", ".yml": "yaml", ".css": "css", ".html": "html",
	".htm": "html", ".node": "napi", ".wasm": "wasm",
};
/** Frontend dialect flags indexed by JavaScript-family loader. */
export const codeLoaders: Partial<Record<Loader, number>> = { js: 0, ts: 1, jsx: 2, tsx: 3 };
const attributeLoaders: Record<string, Loader | undefined> = {
	json: "json", jsonc: "jsonc", toml: "toml", yaml: "yaml",
	file: "file", text: "text", css: "css", html: "html", wasm: "wasm", dataurl: "dataurl",
};
const q = JSON.stringify;

/** Common input directory used to expand output naming templates. */
export function rootOf(entry: string[], root: string | undefined): string {
	if (root !== undefined) return resolve(root);
	let common = dirname(entry[0]);
	for (let i = 1; i < entry.length; i++) {
		let path = relative(common, dirname(entry[i]));
		while (path === ".." || path.startsWith("../") || isAbsolute(path)) {
			const parent = dirname(common);
			if (parent === common) break;
			common = parent;
			path = relative(common, dirname(entry[i]));
		}
	}
	return common;
}

/** Format an input path for diagnostics and metafiles. */
export function display(path: string): string { return relative(process.cwd(), path) || path; }
function glob(pattern: string, text: string): boolean {
	let at = 0;
	let i = 0;
	let star = -1;
	let start = 0;
	while (i < text.length) {
		if (pattern[at] === "*") { star = at++; start = i; }
		else if (pattern[at] === text[i]) { at++; i++; }
		else if (star !== -1) { at = star + 1; i = ++start; }
		else return false;
	}
	while (pattern[at] === "*") at++;
	return at === pattern.length;
}

function bare(path: string): boolean {
	return !path.startsWith(".") && !isAbsolute(path) && !path.includes(":");
}

async function bytesOf(value: BuildSource): Promise<Uint8Array> {
	if (typeof value === "string") return encoder.encode(value);
	if (ArrayBuffer.isView(value)) return new Uint8Array(value.buffer, value.byteOffset, value.byteLength);
	if (value instanceof ArrayBuffer) return new Uint8Array(value);
	const blob = blobInternal(value);
	if (blob) return blobBytes(blob);
	throw new TypeError("Bun.build files must contain strings, Blobs, or buffers");
}

function defines(options: Options): Definition[] {
	const found: Record<string, string> = Object.create(null);
	if (options.env && options.env !== "disable") {
		const prefix = options.env === "inline" ? "" : options.env.slice(0, -1);
		const env = process.env;
		for (const name in env) if (name.startsWith(prefix)) found[`process.env.${name}`] = q(env[name]);
	}
	if (options.target === "browser") found["process.env.NODE_ENV"] ??= q("development");
	for (const name in options.define) if (Object.hasOwn(options.define!, name)) found[name] = options.define[name];
	const result: Definition[] = [];
	for (const name in found) {
		const value = found[name];
		let code = value;
		let shared = false;
		try {
			const parsed: unknown = JSON.parse(value);
			shared = parsed !== null && typeof parsed === "object";
			if (shared) code = `JSON.parse(${q(value)})`;
		} catch {
			if (!/^[$_\p{ID_Start}][$\u200c\u200d_\p{ID_Continue}]*$/u.test(value)) code = q(value);
		}
		result.push({ name, code, shared });
	}
	return result;
}

function position(node: Pick<Module, "text" | "path">, line: number, column: number, request?: string): DiagnosticPosition {
	const parts = node.text.split("\n");
	const lineText = (parts[line - 1] ?? "").replace(/\r$/, "");
	let index = column - 1;
	let length = 1;
	if (request !== undefined) {
		const quoted = [lineText.indexOf(`"${request}"`, index), lineText.indexOf(`'${request}'`, index)];
		const found = quoted.filter((n) => n >= 0).sort((a, b) => a - b)[0];
		if (found !== undefined) index = found;
		length = encoder.encode(request).byteLength + 2;
	}
	let offset = encoder.encode(lineText.slice(0, index)).byteLength;
	for (let i = 0; i < line - 1 && i < parts.length; i++) offset += encoder.encode(parts[i]).byteLength + 1;
	return { lineText, file: display(node.path), namespace: "file", line, column: index + 1, length, offset };
}

/** Create a synthetic JS module exporting a single expression. */
export function generated(source: string): Parsed {
	return { code: [[1, "const ", 0, " = ", source, ";\n"]], exports: [["default", 0]],
		dependencies: [], requests: [], names: [], async: false, requires: false, meta: false, cjs: false, shebang: null };
}

function jsPrep(text: string, flags: number, options: Options, names: string): Parsed | ParseError {
	const jsx = options.jsx;
	const runtime = jsx?.runtime === "classic" ? "react" : jsx?.development === false ? "react-jsx" : undefined;
	return JSON.parse(prepareBundle(text, flags, runtime, jsx?.factory, jsx?.fragment, jsx?.importSource, names));
}

type Chunk = { template: string; kind: "entry-point" | "chunk"; loader: Loader; hash?: string; path?: string };

/** Per-build dependency graph and work queue for asynchronous plugin hooks. */
export class Graph {
	readonly nodes = new Map<string, Module>();
	readonly virtual = new Map<string, BuildSource>();
	readonly logs: BuildOutput["logs"] = [];
	readonly assets = new Map<string, BuildArtifact>();
	readonly chunks = new Map<Module, Chunk>();
	readonly defs: Definition[];
	readonly defNames: string;
	prefix = "$bundle$";

	private readonly waiting = new Map<string, Link[]>();
	private active = 0;
	private readonly deferred: (() => void)[] = [];
	private idle?: () => void;

	constructor(readonly options: Options, readonly root: string, readonly plugins?: BuildPlugins) {
		for (const path in options.files) if (Object.hasOwn(options.files!, path)) this.virtual.set(resolve(path), options.files[path]);
		this.defs = defines(options);
		this.defNames = this.defs.map((def) => def.name).join("\n");
	}

	// A load can wait for every non-deferred resolve/load to finish. Never wait for
	// child modules inside a load: a cycle, or two deferred siblings, must make progress.
	private advance(): void {
		if (this.active !== this.deferred.length) return;
		if (this.active === 0) this.idle?.();
		else for (const resume of this.deferred.splice(0)) resume();
	}

	private track(job: () => Promise<void>): void {
		this.active++;
		Promise.resolve().then(job).catch((error) => {
			this.logs.push(diagnostic(error instanceof Error ? error.message : String(error)));
		}).finally(() => { this.active--; this.advance(); });
	}

	drain(): Promise<void> {
		if (!this.active) return Promise.resolve();
		const gate = Promise.withResolvers<void>();
		this.idle = gate.resolve;
		return gate.promise;
	}

	private defer(): Promise<void> {
		const gate = Promise.withResolvers<void>();
		this.deferred.push(gate.resolve);
		this.advance();
		return gate.promise;
	}

	virtualPath(path: string): string | undefined {
		if (this.virtual.has(path)) return path;
		for (const ext of extensions) if (this.virtual.has(path + ext)) return path + ext;
		for (const ext of extensions) if (this.virtual.has(`${path}/index${ext}`)) return `${path}/index${ext}`;
		const js = extname(path);
		if (js === ".js" || js === ".jsx") {
			for (const ext of [".ts", ".tsx"]) {
				const ts = path.slice(0, -js.length) + ext;
				if (this.virtual.has(ts)) return ts;
			}
		}
	}

	resolve(path: string, from: string, entry = false, require = false): string | null {
		let absolute: string | undefined;
		if (path.startsWith("file:")) absolute = fileURLToPath(path);
		else if (entry || isAbsolute(path) || path.startsWith("./") || path.startsWith("../")) absolute = resolve(from, path);
		if (absolute !== undefined) {
			const virtual = this.virtualPath(absolute);
			if (virtual !== undefined) return virtual;
		}
		if (bare(path)) {
			for (let here = from; ; here = dirname(here)) {
				const result = this.virtualPath(resolve(here, "node_modules", path));
				if (result) return result;
				if (here === dirname(here)) break;
			}
		}
		return resolveBuild(absolute ?? path, from, require, this.options.target, this.options.conditionList);
	}

	isExternal(path: string): boolean {
		return (this.options.packages === "external" && bare(path)) || /^(https?:|data:)/.test(path) ||
			this.options.external.some((pattern) => glob(pattern, path) || (bare(path) && !pattern.includes("*") && path.startsWith(`${pattern}/`)));
	}

	missing(node: Module, path: string, line: number, column: number, kind: string): void {
		const suggestion = bare(path) ? ' Maybe you need to "bun install"?' : "";
		this.logs.push(resolveMessage(`Could not resolve: ${q(path)}${suggestion}`, "ERR_MODULE_NOT_FOUND", path, "", kind,
			undefined, position(node, line, column, path)));
	}

	request(spec: string, kind: string, from?: Module, override: string | null = null, line = 1, column = 1, original?: string, externalURL = false): Link {
		const link: Link = { path: spec, attrs: override === null ? "" : ` with { type: ${q(override)} }`, external: false };
		const meta: ImportMeta = { path: spec, kind };
		from?.imports.push(meta);
		this.track(async () => {
			const ns = from?.namespace ?? "file";
			const hook = await this.plugins?.resolve(spec, from?.path ?? "", ns, kind);
			const external = hook ? hook.external : externalURL || from && this.isExternal(spec);
			let target: string | null;
			if (hook || external) target = hook?.path ?? spec;
			else if (ns !== "file") target = null;
			else target = this.resolve(from?.web && spec.startsWith("/") ? `.${spec}` : spec,
				from?.web && spec.startsWith("/") ? process.cwd() : from ? dirname(from.path) : process.cwd(), !from, kind.startsWith("require-"));
			if (target === null && original && original !== spec && bare(original) && from?.web) target = this.resolve(original, dirname(from.path));
			if (target === null) {
				if (from) this.missing(from, spec, line, column, kind);
				else this.logs.push(diagnostic(`ModuleNotFound resolving ${q(spec)} (entry point)`));
				return;
			}
			link.path = target;
			link.external = !!external || (!hook && !isAbsolute(target));
			if (link.external) {
				if (!from) this.logs.push(diagnostic(`Entry point cannot be external: ${q(spec)}`));
				else if (!external && (this.options.target === "browser" || (this.options.target !== "bun" && /^bun(:|$)/.test(target)))) {
					this.logs.push(diagnostic(`Cannot bundle builtin ${q(spec)} for ${this.options.target}; mark it external or use a server target`, position(from, line, column, spec)));
				}
				meta.path = target; meta.external = true;
				return;
			}
			const namespace = hook?.namespace ?? "file";
			meta.path = namespace === "file" ? display(target) : `${namespace}:${target}`;
			meta.original = spec;
			const extension = extname(target);
			const configured = this.options.loader?.[extension] ?? defaults[extension] ?? (namespace === "file" ? "file" : "js");
			const loader = override === null ? configured : Object.hasOwn(attributeLoaders, override) ? attributeLoaders[override] : undefined;
			if (!loader) {
				this.logs.push(diagnostic(`The ${q(override)} import attribute is not supported (${q(target)})`));
				return;
			}
			const key = `${namespace}\0${target}\0${loader}`;
			const cached = this.nodes.get(key);
			if (cached) { link.node = cached; return; }
			const waiting = this.waiting.get(key);
			if (waiting) { waiting.push(link); return; }
			const links = [link];
			this.waiting.set(key, links);
			const pluginLoader = override || this.options.loader?.[extension] || Object.hasOwn(defaults, extension) ? loader : "js";
			const node = await this.load(key, target, namespace, loader, pluginLoader);
			this.waiting.delete(key);
			for (const edge of links) edge.node = node;
		});
		return link;
	}

	private async load(cacheKey: string, path: string, namespace: string, loader: Loader, pluginLoader: Loader): Promise<Module | undefined> {
		let bytes: Uint8Array;
		try {
			const hook = await this.plugins?.load(path, namespace, pluginLoader, () => this.defer());
			if (hook) { loader = hook.loader; bytes = await bytesOf(hook.contents); }
			else if (namespace !== "file") throw new Error(`No loader for namespace ${q(namespace)}`);
			else bytes = this.virtual.has(path) ? await bytesOf(this.virtual.get(path)!) : readFileSync(path);
		}
		catch (error) {
			this.logs.push(diagnostic(`Could not read ${q(path)}: ${error instanceof Error ? error.message : String(error)}`));
			return;
		}
		const text = loader === "file" || loader === "wasm" || loader === "dataurl" || loader === "base64" ? "" : decoder.decode(bytes);
		let web: WebDocument | undefined;
		let url: string | undefined;
		let parsed: Parsed | ParseError;
		let asset: BuildArtifact | undefined;
		try {
			const flags = codeLoaders[loader];
			if (flags !== undefined) {
				parsed = jsPrep(text, flags, this.options, this.defNames);
			} else {
				switch (loader) {
					case "json": case "jsonc": case "toml": case "yaml": {
						const value: unknown = loader === "json" ? JSON.parse(text) : loader === "jsonc" ? parseJSONC(text) :
							loader === "toml" ? TOML.parse(text) : YAML.parse(text);
						const serialized = q(value);
						parsed = generated(`JSON.parse(${q(serialized)})`);
						if (typeof value === "object" && value !== null && !Array.isArray(value)) {
							let id = 1;
							for (const key in value) {
								if (key === "default" || !Object.hasOwn(value, key)) continue;
								parsed.exports.push([key, id]);
								parsed.code.push([1, "const ", id++, " = ", 0, `[${q(key)}];\n`]);
							}
						}
						break;
					}
					case "text": parsed = generated(q(text)); break;
					case "empty": parsed = generated("undefined"); break;
					case "base64": parsed = generated(q(Buffer.from(bytes).toString("base64"))); break;
					case "dataurl":
						url = `data:${mimeTypeOfFileName(path) ?? "application/octet-stream"};base64,${Buffer.from(bytes).toString("base64")}`;
						parsed = generated(q(url));
						break;
					case "css": case "html":
						web = parseWeb(loader, text, relative(this.root, path), this.options.minify);
						parsed = generated("{}");
						break;
					case "wasm": case "file": {
						const template = this.options.assetName;
						const hash = digest(bytes);
						const out = pathOf(template, path, this.root, extname(path).slice(1), hash, this.options);
						if (this.assets.has(out)) {
							this.logs.push(diagnostic(`Multiple files share the same output path ${q(out)}`));
							return;
						}
						asset = artifact(bytes, mimeTypeOfFileName(path) ?? "application/octet-stream", {
							path: out, kind: "asset", loader: "file", hash: hash.slice(0, hashLength(template)), sourcemap: null,
						});
						this.assets.set(out, asset);
						parsed = generated("undefined");
						break;
					}
					default:
						this.logs.push(diagnostic(`The ${q(loader)} loader is not supported by the JavaScript linker (${q(path)})`));
						return;
				}
			}
		} catch (error) {
			this.logs.push(diagnostic(`${error instanceof Error ? error.message : String(error)} in ${q(path)}`));
			return;
		}
		if ("error" in parsed) {
			const node = { text, path };
			this.logs.push(diagnostic(parsed.error, position(node, parsed.line, parsed.column)));
			return;
		}
		if ((extname(path) === ".cjs" || extname(path) === ".cts") && parsed.dependencies.length === 0 && parsed.exports.length === 0) parsed.cjs = true;
		const node: Module = {
			id: this.nodes.size, path, text, size: bytes.byteLength, loader, parsed, links: [],
			imports: [], importsById: new Map(), direct: new Map(), stars: [], asset, namespace, requests: [], web, webLinks: [], url,
		};
		this.nodes.set(cacheKey, node);
		for (const [spec, attrs, line, column, bindings] of parsed.dependencies) {
			const link = this.request(spec, "import-statement", node, attrs, line, column);
			node.links.push(link);
			for (const [id, imported] of bindings) node.importsById.set(id, [link, imported]);
		}
		for (const record of parsed.exports) {
			const [name, id] = record;
			if (name === null) node.stars.push(node.links[id]);
			else if (node.direct.has(name)) this.logs.push(diagnostic(`Multiple exports with the same name ${q(name)}`));
			else node.direct.set(name, record);
		}
		for (const [kind, spec, line, column] of parsed.requests) {
			if (spec === null) {
				node.requests.push(undefined);
				if (!this.options.allowUnresolved.includes("*") && !this.options.allowUnresolved.includes("")) {
					this.logs.push(diagnostic(`Unresolved ${kind} specifier`, position(node, line, column)));
				}
				continue;
			}
			node.requests.push(this.request(spec, kind, node, null, line, column));
		}
		if (web) for (const ref of web.refs) {
			node.webLinks.push(this.request(ref.path, ref.kind, node,
				ref.kind === "url-token" ? loader === "css" ? "dataurl" : "file" : ref.kind === "import-rule" ? "css" : null,
				ref.line, ref.column, ref.original, ref.external));
		}
		return node;
	}
}
