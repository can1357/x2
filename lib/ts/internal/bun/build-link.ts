import { Buffer } from "node:buffer";
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { isBuiltin } from "node:module";
import { basename, dirname, extname, isAbsolute, relative, resolve } from "node:path";
import process from "node:process";
import { fileURLToPath } from "node:url";
import { blobInternal, blobBytes, blobBytesSync } from "internal:blob";
import { parseJSONC } from "internal:modules";
import { wyhash } from "internal:runtime";
import { prepareBundle, resolveBuild } from "internal:transpiler";
import { create as resolveMessage } from "internal:resolve-message";
import type { DiagnosticPosition } from "internal:resolve-message";
import { artifact, diagnostic } from "internal:bun/build-artifact";
import type { BuildArtifact, Loader } from "internal:bun/build-artifact";
import type { BuildMetafile, BuildOutput, BuildSource, ImportMeta, Options } from "internal:bun/build";
import { TOML } from "internal:bun/toml";
import { YAML } from "internal:bun/yaml";
import { mimeTypeOfFileName } from "internal:mime-types";

type Specifier = [binding: number, imported: string | null];
type Dependency = [path: string, loader: string | null, line: number, column: number, bindings: Specifier[]];
type Export = [name: string | null, id: number, origin?: string | null];
type Code = [line: number, ...(string | number)[]];
type Request = [kind: string, name: string | null, line: number, column: number];
type Parsed = {
	dependencies: Dependency[]; exports: Export[]; code: Code[]; names: [number, string][];
	requests: Request[]; async: boolean; requires: boolean; meta: boolean; cjs: boolean; shebang: string | null;
};
type ParseError = { error: string; line: number; column: number };
type Link = { path: string; attrs: string; external: boolean; node?: Module };
type Module = {
	id: number; path: string; text: string; size: number; loader: Loader;
	parsed: Parsed; links: Link[]; imports: ImportMeta[]; importsById: Map<number, [Link, string | null]>;
	direct: Map<string, Export>; stars: Link[]; asset?: BuildArtifact;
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
const codeLoaders: Partial<Record<Loader, number>> = { js: 0, ts: 1, jsx: 2, tsx: 3 };
const attributeLoaders: Record<string, Loader | undefined> = {
	json: "json", jsonc: "jsonc", toml: "toml", yaml: "yaml",
	file: "file", text: "text", css: "css", html: "html", wasm: "wasm",
};
const javascriptType = "text/javascript;charset=utf-8";
const jsonType = "application/json;charset=utf-8";
const alphabet = "0123456789abcdefghjkmnpqrstvwxyz";
const q = JSON.stringify;

function digest(bytes: Uint8Array): string {
	let hash = wyhash(bytes, 0n);
	let result = "";
	for (let i = 0; i < 13; i++) { result += alphabet[Number(hash & 31n)]; hash >>= 5n; }
	return result;
}

function hashLength(template: string): number {
	let size = 8;
	for (const match of template.matchAll(/\[hash(\d+)\]/g)) size = Math.max(size, Math.min(13, Number(match[1])));
	return size;
}

function pathOf(template: string, input: string, root: string, ext: string, hash: string, options: Options): string {
	const directory = relative(root, dirname(input)).split("/").map((part) => part === ".." ? "_.._" : part).join("/");
	const name = basename(input, extname(input));
	const output = template.replace(/\[(dir|name|ext|target|hash\d*)\]/g, (_all, key: string) => {
		if (key === "dir") return directory;
		if (key === "name") return name;
		if (key === "ext") return ext;
		if (key === "target") return options.target;
		return hash.slice(0, key === "hash" ? 8 : Math.max(8, Math.min(13, Number(key.slice(4)))));
	}).replace(/^\/+/, "");
	return options.outdir ? resolve(options.outdir, output) : `./${relative("/", resolve("/", output))}`;
}

function rootOf(entry: string[], root: string | undefined): string {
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

function display(path: string): string { return relative(process.cwd(), path) || path; }
function member(name: string): string { return /^[$_\p{ID_Start}][$\u200c\u200d_\p{ID_Continue}]*$/u.test(name) ? name : q(name); }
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

function generated(source: string): Parsed {
	return { code: [[1, "const ", 0, " = ", source, ";\n"]], exports: [["default", 0]],
		dependencies: [], requests: [], names: [], async: false, requires: false, meta: false, cjs: false, shebang: null };
}

function jsPrep(text: string, flags: number, options: Options, names: string): Parsed | ParseError {
	const jsx = options.jsx;
	const runtime = jsx?.runtime === "classic" ? "react" : jsx?.development === false ? "react-jsx" : undefined;
	return JSON.parse(prepareBundle(text, flags, runtime, jsx?.factory, jsx?.fragment, jsx?.importSource, names));
}

class Graph {
	readonly nodes = new Map<string, Module>();
	readonly virtual = new Map<string, BuildSource>();
	readonly logs: BuildOutput["logs"] = [];
	readonly assets = new Map<string, BuildArtifact>();
	readonly defs: Definition[];
	readonly defNames: string;
	prefix = "$bundle$";

	constructor(readonly options: Options, readonly root: string) {
		for (const path in options.files) if (Object.hasOwn(options.files!, path)) this.virtual.set(resolve(path), options.files[path]);
		this.defs = defines(options);
		this.defNames = this.defs.map((def) => def.name).join("\n");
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

	async load(path: string, override: string | null = null): Promise<Module | undefined> {
		const extension = extname(path);
		const mapping = this.options.loader;
		const configured = (mapping && Object.hasOwn(mapping, extension) ? mapping[extension] : defaults[extension]) ?? "file";
		const loader = override === null ? configured : Object.hasOwn(attributeLoaders, override) ? attributeLoaders[override] : undefined;
		if (loader === undefined) {
			this.logs.push(diagnostic(`The ${q(override)} import attribute is not supported (${q(path)})`));
			return;
		}
		const cacheKey = `${path}\0${loader}`;
		const cached = this.nodes.get(cacheKey);
		if (cached !== undefined) return cached;
		let bytes: Uint8Array;
		try { bytes = this.virtual.has(path) ? await bytesOf(this.virtual.get(path)!) : readFileSync(path); }
		catch (error) {
			this.logs.push(diagnostic(`Could not read ${q(path)}: ${error instanceof Error ? error.message : String(error)}`));
			return;
		}
		const text = loader === "file" ? "" : decoder.decode(bytes);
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
					case "dataurl": parsed = generated(q(`data:${mimeTypeOfFileName(path) ?? "application/octet-stream"};base64,${Buffer.from(bytes).toString("base64")}`)); break;
					case "file": {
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
			imports: [], importsById: new Map(), direct: new Map(), stars: [], asset,
		};
		this.nodes.set(cacheKey, node);
		for (const [spec, attrs, line, column, bindings] of parsed.dependencies) {
			let target = spec;
			let external = this.isExternal(spec);
			let linked: Module | undefined;
			if (!external) {
				const resolved = this.resolve(spec, dirname(path));
				if (resolved === null) this.missing(node, spec, line, column, "import-statement");
				else {
					target = resolved;
					external = !isAbsolute(target);
					if ((target === "bun" || target.startsWith("bun:")) && this.options.target !== "bun") {
						this.logs.push(diagnostic(`Browser build cannot import Bun builtin: ${q(spec)}. When bundling for Bun, set target to 'bun'`, position(node, line, column, spec)));
					} else if (external && this.options.target === "browser") {
						this.logs.push(diagnostic(`Cannot bundle builtin ${q(spec)} for the browser; mark it external or use a server target`, position(node, line, column, spec)));
					}
					if (!external) linked = await this.load(target, attrs);
				}
			}
			const link = { path: target, attrs: attrs === null ? "" : ` with { type: ${q(attrs)} }`, external, node: linked };
			node.links.push(link);
			node.imports.push(external ? { path: target, kind: "import-statement", external: true } :
				{ path: display(target), kind: "import-statement", original: spec });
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
				if (!this.options.allowUnresolved.includes("*") && !this.options.allowUnresolved.includes("")) {
					this.logs.push(diagnostic(`Unresolved ${kind} specifier`, position(node, line, column)));
				}
				continue;
			}
			if (!this.isExternal(spec)) {
				const target = this.resolve(spec, dirname(path), false, kind !== "dynamic-import");
				if (target === null) { this.missing(node, spec, line, column, kind); continue; }
				if (!isBuiltin(target) && !(this.options.target === "bun" && (target === "bun" || target.startsWith("bun:")))) {
					this.logs.push(diagnostic(`Bundling local ${kind} requests is not supported: ${q(spec)}`, position(node, line, column, spec)));
					continue;
				}
			}
			node.imports.push({ path: spec, kind, external: true });
		}
		return node;
	}
}

function walk(node: Module, visited: Set<Module>, result: Module[]): void {
	if (visited.has(node)) return;
	visited.add(node);
	for (const link of node.links) if (link.node) walk(link.node, visited, result);
	result.push(node);
}

type ExportRef = { module: Module; id: number } | { link: Link; name: string | null };
function same(a: ExportRef, b: ExportRef): boolean {
	if ("module" in a) return "module" in b && a.module === b.module && a.id === b.id;
	return "link" in b && a.name === b.name && a.link.node === b.link.node && a.link.path === b.link.path && a.link.attrs === b.link.attrs;
}

function imported(link: Link, name: string | null, seen: Map<Module, Set<string>>): ExportRef | undefined {
	if (link.external || name === null || link.node?.parsed.cjs) return { link, name };
	return link.node ? exported(link.node, name, seen) : undefined;
}

function exported(node: Module, name: string, seen: Map<Module, Set<string>>): ExportRef | undefined {
	let item = seen.get(node);
	if (!item) { item = new Set(); seen.set(node, item); }
	if (item.has(name)) return;
	item.add(name);
	try {
		const record = node.direct.get(name);
		if (record) {
			const [, id, origin] = record;
			if (origin !== undefined) return imported(node.links[id], origin, seen);
			const binding = node.importsById.get(id);
			return binding ? imported(...binding, seen) : { module: node, id };
		}
		if (name === "default") return;
		let match: ExportRef | undefined;
		for (const link of node.stars) {
			const next = imported(link, name, seen);
			if (!next) continue;
			if (match && !same(match, next)) return;
			match = next;
		}
		return match;
	} finally { item.delete(name); }
}

function exportedNames(node: Module, result: Set<string>, external: Set<Link>, visited: Set<Module>, includeDefault: boolean): void {
	if (visited.has(node)) return;
	visited.add(node);
	for (const name of node.direct.keys()) if (includeDefault || name !== "default") result.add(name);
	for (const link of node.stars) {
		if (link.external) external.add(link);
		else if (link.node) exportedNames(link.node, result, external, visited, false);
	}
}

const sourceMapAlphabet = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
function vlq(number: number): string {
	let n = Math.abs(number) * 2 + (number < 0 ? 1 : 0);
	let result = "";
	do {
		const digit = n % 32; n = Math.floor(n / 32);
		result += sourceMapAlphabet[n ? digit + 32 : digit];
	} while (n);
	return result;
}

class Output {
	readonly code: string[] = [];
	readonly mappings: string[] = [];
	readonly sources: Module[] = [];
	readonly sourceIndex = new Map<Module, number>();
	readonly inputs: BuildMetafile["outputs"][string]["inputs"] | undefined;
	line = 0;
	lastMapLine = 0;
	lastSource = 0;
	lastOriginal = 0;

	constructor(readonly withMap: boolean, withMeta: boolean) {
		this.inputs = withMeta ? Object.create(null) : undefined;
	}

	push(text: string, node?: Module, orig = 0): void {
		if (node && this.inputs) {
			const path = display(node.path);
			const input = this.inputs[path] ??= { bytesInOutput: 0 };
			input.bytesInOutput += encoder.encode(text).byteLength;
		}
		if (this.withMap) {
			if (node) {
				let id = this.sourceIndex.get(node);
				if (id === undefined) { id = this.sources.length; this.sources.push(node); this.sourceIndex.set(node, id); }
				this.mappings.push(";".repeat(this.line - this.lastMapLine), "A", vlq(id - this.lastSource), vlq(orig - this.lastOriginal), "A");
				this.lastMapLine = this.line; this.lastSource = id; this.lastOriginal = orig;
			}
			let offset = text.indexOf("\n");
			while (offset >= 0) { this.line++; offset = text.indexOf("\n", offset + 1); }
		}
		this.code.push(text);
	}

	map(path: string): string {
		return q({ version: 3, sources: this.sources.map((node) => relative(dirname(resolve(path)), node.path)),
			sourcesContent: this.sources.map((node) => node.text), names: [], mappings: this.mappings.join("") });
	}
}

function assetReference(options: Options, output: string, asset: string): string {
	if (options.publicPath !== undefined) {
		const name = options.outdir ? relative(resolve(options.outdir), asset) : asset.replace(/^\.\//, "");
		return `${options.publicPath.replace(/\/$/, "")}/${name}`;
	}
	const name = relative(dirname(output), asset);
	return name.startsWith(".") ? name : `./${name}`;
}

function emit(graph: Graph, entry: Module, metafile: BuildMetafile | undefined): BuildArtifact[] {
	const { options, root, prefix } = graph;
	const order: Module[] = [];
	walk(entry, new Set(), order);
	const output = new Output(options.sourcemap !== "none", metafile !== undefined);
	const headers: string[] = [];
	const external = new Map<string, { sideEffect: boolean; path: string; attrs: string; names: Map<string | null, string> }>();
	const namespaces = new Map<Module, string>();
	const cjsNames = new Map<Module, Map<string, string>>();
	const imports: ImportMeta[] = [];
	let next = 0;
	let needsRequire = false;
	const binding = (m: Module, id: number) => `${prefix}m${m.id}_${id}`;
	const cjs = (m: Module) => `${prefix}c${m.id}`;
	const cjsExport = (m: Module, name: string) => {
		if (name === "default") return `${cjs(m)}_default`;
		let names = cjsNames.get(m);
		if (!names) { names = new Map(); cjsNames.set(m, names); }
		let local = names.get(name);
		if (local === undefined) { local = `${cjs(m)}_${names.size}`; names.set(name, local); }
		return local;
	};

	function dependency(link: Link) {
		const key = link.path + "\0" + link.attrs;
		let item = external.get(key);
		if (item === undefined) {
			item = { sideEffect: false, path: link.path, attrs: link.attrs, names: new Map() };
			external.set(key, item);
		}
		return item;
	}

	function reference(ref: ExportRef): string {
		if ("module" in ref) return binding(ref.module, ref.id);
		const { link, name } = ref;
		if (link.external) {
			const item = dependency(link);
			let id = item.names.get(name);
			if (id === undefined) { id = `${prefix}i${next++}`; item.names.set(name, id); }
			return id;
		}
		const node = link.node!;
		if (node.parsed.cjs && name !== null) return cjsExport(node, name);
		let namespace = namespaces.get(node);
		if (namespace !== undefined) return namespace;
		namespace = `${prefix}n${node.id}`;
		namespaces.set(node, namespace);
		if (!node.parsed.cjs) {
			const names = new Set<string>();
			const stars = new Set<Link>();
			exportedNames(node, names, stars, new Set(), true);
			if (stars.size) graph.logs.push(diagnostic(`Cannot materialize a namespace containing external star exports (${q(node.path)})`));
			const getters = [...names].sort().flatMap((name) => {
				const resolved = exported(node, name, new Map());
				if (!resolved) return [];
				const setter = options.deprecatedNamespaceObjectSetters === false ? "" : ", set: () => {}";
				return [`[${q(name)}]: { enumerable: true, get: () => ${reference(resolved)}${setter} }`];
			});
			headers.push(`const ${namespace} = Object.defineProperties(Object.create(null), { ${getters.join(", ")}, [Symbol.toStringTag]: { value: "Module" } });\n`);
		}
		return namespace;
	}

	for (const m of order) {
		for (const link of m.links) if (link.external) dependency(link).sideEffect = true;
		for (const [link, name] of m.importsById.values()) {
			const ref = imported(link, name, new Map());
			if (ref) reference(ref);
			else graph.logs.push(diagnostic(`No matching export in ${q(link.path)} for import ${q(name)}`));
		}
		for (const name of m.direct.keys()) {
			const ref = exported(m, name, new Map());
			if (ref) reference(ref);
			else graph.logs.push(diagnostic(`No matching export for ${q(name)} in ${q(m.path)}`));
		}
		needsRequire ||= m.parsed.requires;
		if (m.parsed.async) {
			if (m.parsed.cjs) graph.logs.push(diagnostic("Top-level await is not supported in CommonJS input"));
			else if (options.format !== "esm") graph.logs.push(diagnostic(`Top-level await is not supported in ${q(options.format)} output`));
			else if (m !== entry) graph.logs.push(diagnostic(`Top-level await in bundled dependencies is not supported (${q(m.path)})`));
		}
		if (m.parsed.meta && options.format !== "esm") graph.logs.push(diagnostic(`import.meta requires esm output (${q(m.path)})`));
		for (const item of m.imports) if (item.external && item.kind !== "import-statement") imports.push(item);
	}
	const names = new Set<string>();
	const stars = new Set<Link>();
	exportedNames(entry, names, stars, new Set(), true);
	const exports = [...names].sort().flatMap((name) => {
		const x = exported(entry, name, new Map());
		return x ? [[name, reference(x)]] : [];
	});
	if (entry.parsed.cjs) exports.push(["default", cjsExport(entry, "default")]);
	if (stars.size && options.format !== "esm") graph.logs.push(diagnostic("External star exports require esm output"));
	if (external.size && options.format === "iife") graph.logs.push(diagnostic("Static external imports are not supported in iife output"));
	if (needsRequire && (options.format === "iife" || options.format === "esm" && options.target === "browser")) {
		graph.logs.push(diagnostic("Runtime require is not supported for iife and browser esm bundles"));
	}
	if (graph.logs.length) return [];

	if (entry.parsed.shebang) output.push(`${entry.parsed.shebang}\n`);
	if (options.banner) output.push(`${options.banner}\n`);
	if (options.format === "iife") output.push('(() => {\n"use strict";\n');
	if (options.format === "cjs") output.push('"use strict";\n');
	if (needsRequire && options.format !== "cjs") {
		if (options.target === "bun") output.push("const require = import.meta.require;\n");
		else output.push(`import { createRequire as ${prefix}createRequire } from "node:module";\nconst require = ${prefix}createRequire(import.meta.url);\n`);
	}
	for (const item of external.values()) {
		const source = q(item.path);
		imports.push({ path: item.path, kind: options.format === "cjs" ? "require-call" : "import-statement", external: true });
		if (options.format === "esm") {
			if (!item.names.size && item.sideEffect) output.push(`import ${source}${item.attrs};\n`);
			const specifiers: string[] = [];
			for (const [name, id] of item.names) {
				if (name === null) output.push(`import * as ${id} from ${source}${item.attrs};\n`);
				else specifiers.push(`${member(name)} as ${id}`);
			}
			if (specifiers.length) output.push(`import { ${specifiers.join(", ")} } from ${source}${item.attrs};\n`);
		} else {
			if (item.attrs) { graph.logs.push(diagnostic("External import attributes require esm output")); return []; }
			const object = `${prefix}i${next++}`;
			output.push(`const ${object} = require(${source});\n`);
			for (const [name, id] of item.names) output.push(`const ${id} = ${name === null ? object : name === "default" ?
				`${object} && ${object}.__esModule ? ${object}.default : ${object}` : `${object}[${q(name)}]`};\n`);
		}
	}
	for (let i = 0; i < graph.defs.length; i++) if (graph.defs[i].shared) output.push(`const ${prefix}d${i} = ${graph.defs[i].code};\n`);
	for (const header of headers) output.push(header);
	function preserveNames(m: Module): void {
		for (const [id, name] of m.parsed.names) {
			output.push(`Object.defineProperty(${binding(m, id)}, "name", { value: ${q(name)}, configurable: true });\n`);
		}
	}
	for (const m of order) if (!m.parsed.cjs) preserveNames(m);
	const template = options.entryName;
	const arbitrary = pathOf(template, entry.path, root, "js", "0000000000000", options);
	if (options.publicPath === undefined && dirname(template).includes("[hash") && order.some((m) => m.asset)) {
		graph.logs.push(diagnostic("Hashed output directories require publicPath when bundling file assets"));
		return [];
	}
	for (const m of order) {
		output.push(`// ${display(m.path).replace(/[\n\r\u2028\u2029]/g, " ")}\n`);
		const cjsModule = m.parsed.cjs;
		if (cjsModule) {
			output.push(`const ${cjs(m)} = { exports: {} };\n(function(module, exports, require, __filename, __dirname) {\n`);
			preserveNames(m);
		}
		if (m.asset) output.push(`const ${binding(m, 0)} = ${q(assetReference(options, arbitrary, m.asset.path))};\n`, m);
		else for (const row of m.parsed.code) {
			let text = "";
			for (let index = 1; index < row.length; index++) {
				const piece = row[index];
				if (typeof piece === "string") text += piece;
				else if (piece === -1) text += `${prefix}g${m.id}_`;
				else if (piece < 0) {
					const index = -2 - piece;
					const def = graph.defs[index];
					text += def.shared ? `${prefix}d${index}` : `(${def.code})`;
				} else {
					const request = m.importsById.get(piece);
					text += request ? reference(imported(...request, new Map())!) : binding(m, piece);
				}
			}
			output.push(text, m, row[0] - 1);
		}
		if (cjsModule) {
			const req = options.format === "cjs" || m.parsed.requires ? "require" : "undefined";
			const filename = options.format === "cjs" ? "__filename" : options.target === "bun" ? "import.meta.path" : q(m.path);
			const dir = options.format === "cjs" ? "__dirname" : options.target === "bun" ? "import.meta.dir" : q(dirname(m.path));
			output.push(`}).call(${cjs(m)}.exports, ${cjs(m)}, ${cjs(m)}.exports, ${req}, ${filename}, ${dir});\n`);
			const value = cjsExport(m, "default");
			output.push(`const ${value} = ${cjs(m)}.exports;\n`);
			for (const [name, id] of cjsNames.get(m) ?? []) output.push(`const ${id} = ${value}[${q(name)}];\n`);
			const ns = namespaces.get(m);
			if (ns) output.push(`const ${ns} = Object.assign(Object.create(null), ${value}, { default: ${value} });\n`);
		}
	}

	if (options.format === "esm") {
		for (const link of stars) output.push(`export * from ${q(link.path)}${link.attrs};\n`);
		if (exports.length) output.push(`export { ${exports.map(([name, id]) => `${id} as ${member(name)}`).join(", ")} };\n`);
	} else if (options.format === "cjs") {
		if (entry.parsed.cjs) output.push(`module.exports = ${cjsExport(entry, "default")};\n`);
		else if (exports.length) {
			const props = exports.map(([name, id]) => `[${q(name)}]: { enumerable: true, get: () => ${id} }`);
			output.push(`Object.defineProperties(module.exports, { __esModule: { value: true }, ${props.join(", ")} });\n`);
		}
	}
	if (options.format === "iife") output.push("})();\n");
	if (options.footer) output.push(`${options.footer}\n`);
	const code = output.code.join("");
	const bytes = encoder.encode(code);
	const hash = digest(bytes);
	const path = pathOf(template, entry.path, root, "js", hash, options);
	let data: Uint8Array = bytes;
	let sourcemap: BuildArtifact | null = null;
	if (options.sourcemap !== "none") {
		const map = encoder.encode(output.map(path));
		if (options.sourcemap === "inline") data = encoder.encode(`${code}\n//# sourceMappingURL=data:application/json;base64,${Buffer.from(map).toString("base64")}\n`);
		else {
			sourcemap = artifact(map, jsonType, { path: `${path}.map`, loader: "file", hash: "00000000", kind: "sourcemap", sourcemap: null });
			if (options.sourcemap === "linked") data = encoder.encode(`${code}\n//# sourceMappingURL=${options.publicPath === undefined ? basename(path) + ".map" :
				assetReference(options, path, sourcemap.path)}\n`);
		}
	}
	if (metafile) metafile.outputs[options.outdir ? display(path) : path] = { bytes: data.byteLength, inputs: output.inputs!,
		imports, exports: exports.map(([name]) => name), entryPoint: display(entry.path) };
	const result = artifact(data, javascriptType, { path, loader: entry.loader, kind: "entry-point", hash: hash.slice(0, hashLength(template)), sourcemap });
	return sourcemap ? [result, sourcemap] : [result];
}

function hasPrefixCollision(nodes: Iterable<Module>, prefix: string): boolean {
	for (const node of nodes) for (const row of node.parsed.code) {
		for (let i = 1; i < row.length; i++) {
			const piece = row[i];
			if (typeof piece === "string" && piece.includes(prefix)) return true;
		}
	}
	return false;
}

export async function bundle(options: Options): Promise<BuildOutput> {
	await Promise.resolve();
	const entries = options.entrypoints.map((entry) => entry.startsWith("file:") ? fileURLToPath(entry) : resolve(entry));
	const graph = new Graph(options, rootOf(entries, options.root));
	const metabuild: BuildMetafile | undefined = options.metafile ? { inputs: Object.create(null), outputs: Object.create(null) } : undefined;
	const roots = new Set<Module>();
	const cwd = process.cwd();
	for (let i = 0; i < entries.length; i++) {
		const path = graph.resolve(entries[i], cwd, true);
		if (path === null) {
			graph.logs.push(diagnostic(`ModuleNotFound resolving ${q(options.entrypoints[i])} (entry point)`));
			continue;
		}
		const node = await graph.load(path);
		if (node) roots.add(node);
	}
	let outputs: BuildArtifact[] = [];
	if (!graph.logs.length) {
		while (hasPrefixCollision(graph.nodes.values(), graph.prefix)) graph.prefix += "$";
		const emitted = new Set<string>();
		for (const entry of roots) {
			const build = entry.asset ? [] : emit(graph, entry, metabuild);
			for (const file of build) {
				if (emitted.has(file.path) || graph.assets.has(file.path)) graph.logs.push(diagnostic(`Multiple files share the same output path ${q(file.path)}`));
				emitted.add(file.path);
				outputs.push(file);
			}
		}
		for (const file of graph.assets.values()) outputs.push(file);
		if (metabuild) for (const m of graph.nodes.values()) {
			const input: BuildMetafile["inputs"][string] = { bytes: m.size, imports: m.imports };
			if (Object.hasOwn(codeLoaders, m.loader)) input.format = m.parsed.cjs ? "cjs" : "esm";
			metabuild.inputs[display(m.path)] = input;
		}
	}
	if (!graph.logs.length && options.outdir) {
		for (const file of outputs) {
			try {
				mkdirSync(dirname(file.path), { recursive: true });
				writeFileSync(file.path, blobBytesSync(blobInternal(file)!)!);
			}
			catch (error) { graph.logs.push(diagnostic(`Could not write ${q(file.path)}: ${error instanceof Error ? error.message : String(error)}`)); }
		}
	}
	const success = graph.logs.length === 0;
	if (!success) {
		if (options.throw !== false) throw new AggregateError(graph.logs, "Bundle failed");
		outputs = [];
	}
	const result: BuildOutput = { outputs, success, logs: graph.logs };
	if (metabuild && success) result.metafile = metabuild;
	return result;
}
