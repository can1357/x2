import { Buffer } from "node:buffer";
import { basename, dirname, relative, resolve } from "node:path";
import { artifact, diagnostic } from "internal:bun/build-artifact";
import type { BuildArtifact, Loader } from "internal:bun/build-artifact";
import type { BuildMetafile, ImportMeta } from "internal:bun/build";
import { display, type Code, type Graph, type Link, type Module } from "internal:bun/build-graph";
import { assetReference, digest, hashLength, pathOf } from "internal:bun/build-output";
import { embeddedAssetPath } from "internal:bun/build-compile";
import { minifyBundle } from "internal:bun/build-minify";

const q = JSON.stringify;
const encoder = new TextEncoder();
const javascriptType = "text/javascript;charset=utf-8";
const jsonType = "application/json;charset=utf-8";

function member(name: string): string { return /^[$_\p{ID_Start}][$\u200c\u200d_\p{ID_Continue}]*$/u.test(name) ? name : q(name); }

function walk(node: Module, visited: Set<Module>, result: Module[]): void {
	if (visited.has(node)) return;
	visited.add(node);
	for (const link of node.links) if (!link.external && link.node) walk(link.node, visited, result);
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

/** Reachability over binding IDs; only rows proven inert by the parser are candidates. */
function shakenRows(entry: Module, modules: Module[], eager: Set<Module>): Set<Code> {
	const discard = new Set<Code>();
	const decls = new Map<Module, Map<number, Code[]>>();
	for (const m of modules) {
		if (!m.parsed.pure?.length || m.parsed.cjs || !eager.has(m)) continue;
		const ids = new Map<number, Code[]>();
		decls.set(m, ids);
		for (const [index, id] of m.parsed.pure) {
			const row = m.parsed.code[index];
			const group = ids.get(id);
			if (group) group.push(row);
			else ids.set(id, [row]);
			discard.add(row);
		}
	}
	if (!discard.size) return discard;
	const usedNamespaces = new Set<Module>();
	function keep(ref: ExportRef | undefined): void {
		if (!ref) return;
		if ("module" in ref) {
			for (const row of decls.get(ref.module)?.get(ref.id) ?? []) if (discard.delete(row)) scan(ref.module, row);
		} else if (ref.name === null && ref.link.node && !ref.link.external) namespace(ref.link.node);
	}
	function namespace(m: Module): void {
		if (usedNamespaces.has(m)) return;
		usedNamespaces.add(m);
		const names = new Set<string>();
		exportedNames(m, names, new Set(), new Set(), true);
		for (const name of names) keep(exported(m, name, new Map()));
	}
	function scan(m: Module, row: Code): void {
		for (let i = 1; i < row.length; i++) {
			const piece = row[i];
			if (typeof piece === "number" && piece >= 0) {
				const dep = m.importsById.get(piece);
				keep(dep ? imported(...dep, new Map()) : { module: m, id: piece });
			} else if (Array.isArray(piece)) {
				const link = m.requests[piece[0]];
				if (link?.node && !link.chunk) namespace(link.node);
			}
		}
	}
	namespace(entry);
	for (const m of modules) {
		if (!eager.has(m)) namespace(m);
		for (const row of m.parsed.code) if (!discard.has(row)) scan(m, row);
	}
	return discard;
}

/** Emit one linked entry or split chunk and its optional source map. */
export function emit(graph: Graph, entry: Module, metafile: BuildMetafile | undefined): BuildArtifact[] {
	const { options, root, prefix } = graph;
	const order: Module[] = [];
	const eager = new Set<Module>();
	walk(entry, eager, order);
	const chunk = graph.chunks.get(entry)!;
	const template = chunk.template;
	const arbitrary = chunk.path ?? pathOf(template, entry.path, root, "js", "0000000000000", options);
	const visited = new Set(eager);
	for (let index = 0; index < order.length; index++) {
		for (const link of order[index].requests) if (link?.node && !link.chunk) walk(link.node, visited, order);
	}
	const asynchronous = new Set<Module>();
	const parents = new Map<Module, Module[]>();
	for (const m of order) {
		if (m.parsed.async) asynchronous.add(m);
		for (const link of m.links) if (link.node && !link.external) {
			const list = parents.get(link.node);
			if (list) list.push(m);
			else parents.set(link.node, [m]);
		}
	}
	for (const m of asynchronous) for (const parent of parents.get(m) ?? []) asynchronous.add(parent);
	const discarded = options.treeShaking === false ? new Set<Code>() : shakenRows(entry, order, eager);
	const output = new Output(options.sourcemap !== "none", metafile !== undefined);
	const headers: string[] = [];
	const external = new Map<string, { sideEffect: boolean; path: string; attrs: string; chunk?: Module; names: Map<string | null, string> }>();
	const namespaces = new Map<Module, string>();
	const cjsNames = new Map<Module, Map<string, string>>();
	const imports: ImportMeta[] = [];
	let next = 0;
	let needsRequire = false;
	let preloader = false;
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

	function specifier(link: Link): string {
		return link.chunk ? assetReference(options, arbitrary, graph.chunks.get(link.chunk)!.path!) : link.path;
	}

	function dependency(link: Link) {
		const key = link.path + "\0" + link.attrs;
		let item = external.get(key);
		if (item === undefined) {
			item = { sideEffect: false, path: specifier(link), attrs: link.chunk ? "" : link.attrs, chunk: link.chunk, names: new Map() };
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

	const init = (m: Module) => `${prefix}load${m.id}`;
	const cache = (m: Module) => `${prefix}cache${m.id}`;
	function linkValue(link: Link, name: string | null): string {
		const target = link.node;
		if (target && !link.external && !eager.has(target)) {
			const ns = `${init(target)}()`;
			if (target.parsed.cjs) {
				if (name === null) return `${init(target)}NS()`;
				if (name === "default") return `${ns}.exports`;
				return `${ns}.exports[${q(name)}]`;
			}
			const value = asynchronous.has(target) ? cache(target) : ns;
			return name === null ? value : `${value}[${q(name)}]`;
		}
		const ref = imported(link, name, new Map());
		return ref ? reference(ref) : "undefined";
	}

	function lazyExport(m: Module, name: string): string {
		const record = m.direct.get(name);
		if (record) {
			const [, id, origin] = record;
			if (origin !== undefined) return linkValue(m.links[id], origin);
			const imported = m.importsById.get(id);
			return imported ? linkValue(...imported) : binding(m, id);
		}
		const link = m.stars.find((link) => imported(link, name, new Map()));
		return link ? linkValue(link, name) : "undefined";
	}

	function requestCode(m: Module, i: number, whole = true): string {
		const link = m.requests[i]!;
		const [kind, original] = m.parsed.requests[i];
		const dynamic = kind === "dynamic-import";
		const replace = (expression: string) => whole ? expression : `(()=>${expression})`;
		if (link.external || link.chunk) {
			const path = specifier(link);
			if (link.chunk && !dynamic) {
				if (options.target === "bun") return replace(`import.meta.require${kind === "require-resolve" ? ".resolve" : ""}(${q(path)})`);
				const ref = { ...link, external: true };
				return replace(reference({ link: ref, name: link.node!.parsed.cjs ? "default" : null }));
			}
			if (link.chunk && options.target === "browser" && options.modulePreload !== false) {
				const deps = preloadPaths(graph, link.chunk, arbitrary);
				if (deps.length) {
					preloader = true;
					return replace(`${prefix}preload(${q(deps)},()=>import(${q(path)}))`);
				}
			}
			const call = dynamic ? "import" : kind === "require-call" ? "require" : "require.resolve";
			if (!whole && path === original) return call;
			return !whole && dynamic && !link.chunk ? `((s,o)=>import(${q(path)},o))` : replace(`${call}(${q(path)})`);
		}
		if (kind === "require-resolve") return replace(q(link.node!.path));
		if (!eager.has(link.node!) && asynchronous.has(link.node!)) {
			if (dynamic) return replace(`${init(link.node!)}().then(()=>${cache(link.node!)})`);
			graph.logs.push(diagnostic(`Cannot require an async module: ${q(link.path)}`));
			return "undefined";
		}
		const ns = dynamic || !link.node!.parsed.cjs ? null : "default";
		const value = linkValue(link, ns);
		return replace(dynamic ? `Promise.resolve().then(()=>${value})` : value);
	}

	const resolved = new Set<Module>();
	function collectImports(m: Module): void {
		if (resolved.has(m)) return;
		resolved.add(m);
		for (const l of m.links) {
			if (l.external) dependency(l).sideEffect = true;
			else if (l.node) collectImports(l.node);
		}
	}
	for (const m of [entry, ...order]) collectImports(m);
	for (const m of order) {
		for (const [link, name] of m.importsById.values()) {
			const ref = imported(link, name, new Map());
			if (ref) linkValue(link, name);
			else graph.logs.push(diagnostic(`No matching export in ${q(link.path)} for import ${q(name)}`));
		}
		for (const name of m.direct.keys()) {
			const ref = exported(m, name, new Map());
			if (ref) {
				if (eager.has(m)) reference(ref);
				else lazyExport(m, name);
			} else graph.logs.push(diagnostic(`No matching export for ${q(name)} in ${q(m.path)}`));
		}
		for (let i = 0; i < m.requests.length; i++) {
			const link = m.requests[i];
			if (link) {
				requestCode(m, i);
				if (link.chunk) imports.push({ path: graph.chunks.get(link.chunk)!.path!, kind: m.parsed.requests[i][0] });
			}
		}
		needsRequire ||= m.parsed.requires || m.parsed.requests.some(([kind], i) =>
			kind.startsWith("require-") && m.requests[i]?.external);
		if (m.parsed.async) {
			if (m.parsed.cjs) graph.logs.push(diagnostic("Top-level await is not supported in CommonJS input"));
			else if (options.format !== "esm") graph.logs.push(diagnostic(`Top-level await is not supported in ${q(options.format)} output`));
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
		imports.push(item.chunk ? { path: graph.chunks.get(item.chunk)!.path!, kind: "import-statement" } :
			{ path: item.path, kind: options.format === "cjs" ? "require-call" : "import-statement", external: true });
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
	if (preloader) output.push(`const ${prefix}seen=new Set();\nfunction ${prefix}preload(paths,load){if(typeof document!=="undefined")for(const path of paths){const url=new URL(path,import.meta.url).href;if(!${prefix}seen.has(url)){${prefix}seen.add(url);const l=document.createElement("link");l.rel="modulepreload";l.crossOrigin="";l.href=url;document.head.appendChild(l)}}return load()}\n`);
	for (const header of headers) output.push(header);
	function preserveNames(m: Module): void {
		if (options.minify === true || options.minify && options.minify.identifiers && !options.minify.keepNames) return;
		for (const [id, name] of m.parsed.names) {
			if (discarded.size && m.parsed.pure?.some(([row, bound]) => bound === id && discarded.has(m.parsed.code[row]))) continue;
			output.push(`Object.defineProperty(${binding(m, id)}, "name", { value: ${q(name)}, configurable: true });\n`);
		}
	}
	for (const m of order) if (eager.has(m) && !m.parsed.cjs) preserveNames(m);
	if (options.publicPath === undefined && dirname(template).includes("[hash") && order.some((m) => m.asset)) {
		graph.logs.push(diagnostic("Hashed output directories require publicPath when bundling file assets"));
		return [];
	}
	for (const m of order) {
		output.push(`// ${display(m.path).replace(/[\n\r\u2028\u2029]/g, " ")}\n`);
		const lazy = !eager.has(m);
		if (lazy) {
			const store = cache(m);
			if (asynchronous.has(m)) {
				// Wait for other imports of the same module, but not a backedge on
				// the current evaluation stack. Its live namespace already exists.
				output.push(`var ${store},${store}Job;\nfunction ${init(m)}(${prefix}chain){for(let c=${prefix}chain;c;c=c.p)if(c.id===${m.id})return;\nreturn ${store}Job ??= Promise.resolve().then(async()=>{const ${prefix}next={id:${m.id},p:${prefix}chain};\n`);
			} else output.push(`var ${store}, ${store}Err;\nfunction ${init(m)}() {\nif (${store}Err) throw ${store}Err[0];\nif (${store}) return ${store};\ntry {\n`);
			if (m.parsed.cjs) output.push(`${store} = { exports: {} };\n`);
			else {
				const names = new Set<string>();
				exportedNames(m, names, new Set(), new Set(), true);
				const props = [...names].sort().filter((name) => exported(m, name, new Map())).map((name) =>
					`[${q(name)}]: { enumerable: true, get: () => ${lazyExport(m, name)} }`);
				props.push(`[Symbol.toStringTag]: { value: "Module" }`);
				output.push(`${store} = Object.defineProperties(Object.create(null), {${props.join(",")}});\n`);
				preserveNames(m);
			}
			for (const link of m.links) if (link.node && !link.external && !eager.has(link.node)) {
				output.push(asynchronous.has(link.node) ? `await ${init(link.node)}(${prefix}next);\n` : `${init(link.node)}();\n`);
			}
		}
		const cjsModule = m.parsed.cjs;
		if (cjsModule) {
			output.push(`const ${cjs(m)} = ${lazy ? cache(m) : "{ exports: {} }"};\n(function(module, exports, require, __filename, __dirname) {\n`);
			preserveNames(m);
		}
		if (m.asset) output.push(`const ${binding(m, 0)} = ${q(options.compile ? embeddedAssetPath(options, m.asset.path) :
			assetReference(options, arbitrary, m.asset.path))};\n`, m);
		else for (const row of m.parsed.code) {
			if (discarded.has(row)) continue;
			let text = "";
			for (let index = 1; index < row.length; index++) {
				const piece = row[index];
				if (typeof piece === "string") text += piece;
				else if (Array.isArray(piece)) text += requestCode(m, ...piece);
				else if (piece === -1) text += `${prefix}g${m.id}_`;
				else if (piece < 0) {
					const index = -2 - piece;
					const def = graph.defs[index];
					text += def.shared ? `${prefix}d${index}` : `(${def.code})`;
				} else {
					const request = m.importsById.get(piece);
					text += request ? request[1] !== null && !eager.has(request[0].node!) && !request[0].external ?
						`(0,${linkValue(...request)})` : linkValue(...request) : binding(m, piece);
				}
			}
			output.push(text, m, row[0] - 1);
		}
		if (cjsModule) {
			const req = options.format === "cjs" || needsRequire ? "require" : "undefined";
			const filename = options.format === "cjs" ? "__filename" : options.target === "bun" ? "import.meta.path" : q(m.path);
			const dir = options.format === "cjs" ? "__dirname" : options.target === "bun" ? "import.meta.dir" : q(dirname(m.path));
			output.push(`}).call(${cjs(m)}.exports, ${cjs(m)}, ${cjs(m)}.exports, ${req}, ${filename}, ${dir});\n`);
			const value = cjsExport(m, "default");
			output.push(`const ${value} = ${cjs(m)}.exports;\n`);
			for (const [name, id] of cjsNames.get(m) ?? []) output.push(`const ${id} = ${value}[${q(name)}];\n`);
			const ns = namespaces.get(m);
			if (ns) output.push(`const ${ns} = Object.assign(Object.create(null), ${value}, { default: ${value} });\n`);
		}
		if (lazy) {
			const store = cache(m);
			if (asynchronous.has(m)) output.push("});\n}\n");
			else output.push(`return ${store};\n} catch (e) { ${m.parsed.cjs ? `${store}=undefined` : `${store}Err=[e]`}; throw e; }\n}\n`);
			if (m.parsed.cjs) output.push(`var ${store}NS;\nfunction ${init(m)}NS(){ const v=${init(m)}().exports; return ${store}NS ??= Object.assign(Object.create(null),v,{default:v}); }\n`);
		}
	}

	if (options.format === "esm") {
		for (const link of stars) output.push(`export * from ${q(specifier(link))}${link.chunk ? "" : link.attrs};\n`);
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
	const code = minifyBundle(output.code.join(""), options.minify, options.sourcemap !== "none");
	const bytes = encoder.encode(code);
	const hash = chunk.hash ?? digest(bytes);
	const path = chunk.path ?? pathOf(template, entry.path, root, "js", hash, options);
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
	const result = artifact(data, javascriptType, { path, loader: chunk.loader, kind: chunk.kind, hash: hash.slice(0, hashLength(template)), sourcemap });
	return sourcemap ? [result, sourcemap] : [result];
}

/** Detect literal text that would capture a generated linker identifier. */
export function hasPrefixCollision(nodes: Iterable<Module>, prefix: string): boolean {
	for (const node of nodes) for (const row of node.parsed.code) {
		for (let i = 1; i < row.length; i++) {
			const piece = row[i];
			if (typeof piece === "string" && piece.includes(prefix)) return true;
		}
	}
	return false;
}

/** Partition shared static closures and lazy roots into independently loadable ESM outputs. */
export function collectChunks(graph: Graph): void {
	const publicRoots = new Set(graph.chunks.keys());
	const { chunks, options } = graph;
	for (const m of graph.nodes.values()) for (let i = 0; i < m.requests.length; i++) {
		const link = m.requests[i];
		const kind = m.parsed.requests[i][0];
		if (link?.node && (kind === "dynamic-import" || (kind === "require-call" && options.target === "bun" &&
			options.splitRequire !== false && !link.node.parsed.cjs)) && !chunks.has(link.node)) {
			chunks.set(link.node, { template: options.chunkName, kind: "chunk", loader: link.node.loader });
			publicRoots.add(link.node);
		}
	}
	// A boundary owns its private static closure. Promote the first module with
	// multiple owners, then repeat: two promoted boundaries can share a child too.
	for (;;) {
		const owners = new Map<Module, number>();
		for (const root of chunks.keys()) {
			const seen = new Set<Module>();
			function visit(m: Module): void {
				if (seen.has(m)) return;
				seen.add(m);
				owners.set(m, (owners.get(m) ?? 0) + 1);
				for (const link of [...m.links, ...m.requests]) if (link?.node && !chunks.has(link.node)) visit(link.node);
			}
			visit(root);
		}
		let changed = false;
		for (const [m, count] of owners) for (const link of [...m.links, ...m.requests]) {
			if (link?.node && (owners.get(link.node) ?? 0) > count && !chunks.has(link.node)) {
				chunks.set(link.node, { template: options.chunkName, kind: "chunk", loader: "js" });
				changed = true;
			}
		}
		if (!changed) break;
	}
	// A flattened body executes after *all* native ESM imports. If an earlier
	// private subtree executes before a later chunk import, keep it an ESM
	// dependency too; otherwise splitting would reorder observable effects.
	for (const root of chunks.keys()) {
		const seen = new Set<Module>();
		const pending: Module[] = [];
		function visit(node: Module): void {
			if (seen.has(node)) return;
			seen.add(node);
			for (const edge of node.links) {
				if (edge.external || edge.node && chunks.has(edge.node)) {
					for (const before of pending.splice(0)) if (!chunks.has(before)) {
						chunks.set(before, { template: options.chunkName, kind: "chunk", loader: "js" });
					}
				} else if (edge.node) visit(edge.node);
			}
			if (node !== root && node.parsed.code.length !== (node.parsed.pure?.length ?? 0)) pending.push(node);
		}
		visit(root);
	}
	const folded = new Map<Module, Module>();
	if (options.minChunkSize) {
		// Extra exports must not leak into an observable module namespace. Only
		// combine private, statically named, side-effect-free leaf chunks.
		const incoming = new Map<Module, Set<Module>>();
		for (const m of graph.nodes.values()) {
			for (const edge of m.links) if (edge.node && chunks.has(edge.node)) {
				let parents = incoming.get(edge.node);
				if (!parents) { parents = new Set(); incoming.set(edge.node, parents); }
				parents.add(m);
				if (m.stars.includes(edge) || [...m.importsById.values()].some(([l, name]) => l === edge && name === null) ||
					[...m.direct.values()].some(([, id, origin]) => origin === null && m.links[id] === edge)) publicRoots.add(edge.node);
			}
			for (const edge of m.requests) if (edge?.node) publicRoots.add(edge.node);
		}
		const hosts: { m: Module; parents: Set<Module>; size: number }[] = [];
		for (const m of chunks.keys()) {
			const parents = incoming.get(m);
			if (!parents || publicRoots.has(m) || m.links.length || m.parsed.cjs || m.requests.length ||
				m.parsed.code.length !== m.parsed.pure?.length || m.size > options.minChunkSize) continue;
			const host = hosts.find((h) => {
				if (h.size + m.size > options.minChunkSize!) return false;
				for (const parent of parents) if (!h.parents.has(parent)) return false;
				for (const name of m.direct.keys()) if (h.m.direct.has(name)) return false;
				return true;
			});
			if (!host) { hosts.push({ m, parents, size: m.size }); continue; }
			const index = host.m.links.length;
			host.m.links.push({ path: m.path, attrs: "", external: false, node: m });
			for (const name of m.direct.keys()) host.m.direct.set(name, [name, index, name]);
			host.size += m.size;
			folded.set(m, host.m);
			chunks.delete(m);
		}
	}
	if (chunks.size <= 1 && ![...graph.nodes.values()].some((m) => m.requests.some((l) => l?.node && chunks.has(l.node)))) return;

	// Name mutually importing chunks before rendering any import specifier.
	const settings = q([options.target, options.format, options.minify, options.banner, options.footer, options.jsx, graph.defs,
		options.publicPath, options.entryName, options.chunkName, options.assetName, options.sourcemap, options.modulePreload,
		options.deprecatedNamespaceObjectSetters, options.treeShaking, options.compile, graph.prefix]);
	const seeds = new Map<Module, string>();
	function fingerprint(root: Module): string {
		const members: string[] = [];
		const seen = new Set<Module>();
		function visit(m: Module): void {
			if (seen.has(m)) return;
			seen.add(m);
			let seed = seeds.get(m);
			if (seed === undefined) {
				seed = digest(encoder.encode(q([m.namespace, relative(graph.root, m.path), m.loader, m.id, chunks.get(m)?.template,
					m.asset?.hash ?? m.text, m.text ? null : m.parsed.code, m.imports,
				m.links.map((l) => l.node && folded.get(l.node)?.id)])));
				seeds.set(m, seed);
			}
			members.push(seed);
			for (const link of [...m.links, ...m.requests, ...m.webLinks]) if (link?.node) {
				visit(link.node);
				const host = folded.get(link.node);
				if (host) visit(host);
			}
		}
		visit(root);
		return digest(encoder.encode(settings + members.join("")));
	}
	for (const [m, chunk] of chunks) {
		chunk.hash = fingerprint(m);
		chunk.path = pathOf(chunk.template, m.path, graph.root, "js", chunk.hash, options);
	}
	for (const m of [...graph.nodes.values(), ...chunks.keys()]) {
		for (const link of m.links) if (link.node && (chunks.has(link.node) || folded.has(link.node) && folded.get(link.node) !== m)) {
			for (const [edge, importedName] of m.importsById.values()) if (edge === link && importedName !== null &&
				!link.node.parsed.cjs && !exported(link.node, importedName, new Map())) {
				graph.logs.push(diagnostic(`No matching export in ${q(link.path)} for import ${q(importedName)}`));
			}
			link.external = true; link.chunk = folded.get(link.node) ?? link.node;
		}
		for (const link of m.requests) if (link?.node && chunks.has(link.node)) link.chunk = link.node;
	}
}

/** Statically imported chunk URLs, excluding the chunk the browser is already fetching. */
export function preloadPaths(graph: Graph, root: Module, output: string): string[] {
	const paths = new Set<string>();
	const seen = new Set<Module>();
	function visit(m: Module): void {
		if (seen.has(m)) return;
		seen.add(m);
		for (const l of m.links) {
			if (l.chunk && l.chunk !== root) paths.add(assetReference(graph.options, output, graph.chunks.get(l.chunk)!.path!));
			if (l.node) visit(l.node);
		}
	}
	visit(root);
	return [...paths];
}
