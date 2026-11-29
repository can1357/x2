import { mkdirSync, writeFileSync } from "node:fs";
import { dirname, relative, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { blobInternal, blobBytesSync } from "internal:blob";
import { artifact, diagnostic } from "internal:bun/build-artifact";
import type { BuildArtifact, Loader } from "internal:bun/build-artifact";
import type { BuildMetafile, BuildOutput, Options } from "internal:bun/build";
import { compileExecutable } from "internal:bun/build-compile";
import { codeLoaders, display, generated, Graph, rootOf, type Export, type Module } from "internal:bun/build-graph";
import { collectChunks, emit, hasPrefixCollision, preloadPaths } from "internal:bun/build-js";
import { assetReference, digest, hashLength, pathOf } from "internal:bun/build-output";
import type { BuildPlugins } from "internal:bun/build-plugins";
import { cssExports, renderHTML, renderCSS, htmlManifest, type WebDocument } from "internal:bun/build-web";

const q = JSON.stringify;
const encoder = new TextEncoder();

function webArtifact(graph: Graph, m: Module, text: string, template: string, ext: "css" | "html", meta?: BuildMetafile): BuildArtifact {
	const bytes = encoder.encode(text);
	const hash = digest(bytes);
	const path = pathOf(template, m.path, graph.root, ext, hash, graph.options);
	if (meta) meta.outputs[graph.options.outdir ? display(path) : path] = { bytes: bytes.byteLength, inputs: {
		[display(m.path)]: { bytesInOutput: bytes.byteLength } }, imports: [], exports: [], entryPoint: display(m.path) };
	return artifact(bytes, `text/${ext};charset=utf-8`, { path, kind: ext === "css" ? "asset" : "entry-point",
		loader: m.loader, hash: hash.slice(0, hashLength(template)), sourcemap: null });
}

/** Link web documents and script graphs before publishing any output to disk. */
function linkGraph(graph: Graph, roots: Set<Module>, meta?: BuildMetafile): BuildArtifact[] {
	const { options, chunks } = graph;
	// Async plugin completion order must not change generated identifiers or hashes.
	const numbered = new Set<Module>();
	function number(m: Module): void {
		if (numbered.has(m)) return;
		m.id = numbered.size;
		numbered.add(m);
		for (const link of [...m.links, ...m.requests, ...m.webLinks]) if (link?.node) number(link.node);
	}
	for (const root of roots) number(root);
	const docs = new Map<WebDocument, Module>();
	const pages = new Map<Module, Module>();
	const outputs: BuildArtifact[] = [];
	const pageOutputs: BuildArtifact[] = [];
	for (const m of graph.nodes.values()) if (m.web) docs.set(m.web, m);
	for (const root of roots) if (!root.web && (root.loader !== "file" || !root.asset)) {
		chunks.set(root, { template: options.entryName, kind: "entry-point", loader: root.loader });
	}
	for (const [doc, m] of docs) {
		if (m.loader === "css") {
			const names = cssExports(doc, (d, i) => docs.get(d)!.webLinks[i]?.node?.web);
			m.parsed = generated(`JSON.parse(${q(q(names))})`);
			for (const name in names) {
				if (name === "default" || !Object.hasOwn(names, name)) continue;
				const value = names[name];
				const id = m.direct.size;
				const exp: Export = [name, id];
				m.direct.set(name, exp); m.parsed.exports.push(exp);
				m.parsed.code.push([1, "const ", id, ` = ${q(value)};\n`]);
			}
		} else {
			const scripts = m.webLinks.filter((l) => l.node && !l.node.asset && !l.node.web && Object.hasOwn(codeLoaders, l.node.loader));
			const source = { ...m, id: graph.nodes.size + pages.size, links: scripts, web: undefined,
				parsed: { ...m.parsed, code: [], exports: [] }, direct: new Map<string, Export>() };
			chunks.set(source, { template: options.chunkName, kind: "entry-point", loader: "html" });
			pages.set(m, source);
		}
	}
	if (options.splitting) collectChunks(graph);
	function stylesheet(m: Module, css: Module[], template: string): BuildArtifact | undefined {
		if (!css.length) return;
		const text = renderCSS(css.map((n) => n.web!), (doc, i) => {
			const target = docs.get(doc)!.webLinks[i]?.node;
			if (target?.web) return target.web;
			if (target?.url) return target.url;
			return target?.asset ? assetReference(options, pathOf(template, m.path, graph.root, "css", "", options), target.asset.path) : undefined;
		}, options.minify);
		return webArtifact(graph, m, text, template, "css", meta);
	}
	function styles(m: Module): Module[] {
		const seen = new Set<Module>();
		const css: Module[] = [];
		function visit(n: Module): void {
			if (seen.has(n)) return;
			seen.add(n);
			if (n.loader === "css") css.push(n);
			for (const l of n.links) if (l.node) visit(l.node);
			for (const l of n.requests) if (l?.node && !l.chunk) visit(l.node);
		}
		visit(m);
		return css;
	}

	const publicOutput = (path: string) => options.outdir ? `./${relative(resolve(options.outdir), path)}` : path;
	for (const [m, source] of pages) {
		const [js, map] = emit(graph, source, meta);
		if (!js) continue;
		const css = stylesheet(m, [...new Set([...m.webLinks.flatMap((l) => l.node?.loader === "css" ? [l.node] : []), ...styles(source)])], options.chunkName);
		const base = pathOf(options.entryName, m.path, graph.root, "html", "0000000000000", options);
		const ref = (file: BuildArtifact) => assetReference(options, base, file.path);
		const html = renderHTML(m.web!, (i) => {
			const edge = m.webLinks[i].node;
			return edge?.asset ? ref(edge.asset) : edge?.loader === "css" && css ? ref(css) : edge ? ref(js) : undefined;
		}, { js: ref(js), css: css && ref(css), preloads: options.splitting && options.target === "browser" && options.modulePreload !== false ?
			preloadPaths(graph, source, base) : undefined }, options.minify);
		const page = webArtifact(graph, m, html, options.entryName, "html", meta);
		const files = [js, page];
		if (css) files.push(css);
		pageOutputs.push(...files);
		if (map) pageOutputs.push(map);
		if (options.target !== "bun") {
			m.direct.clear();
			m.parsed.code = [];
			m.parsed.exports = [];
			continue;
		}
		const items: { input: string; path: string; artifact: BuildArtifact; loader: Loader; isEntry: boolean }[] =
			files.map((file, i) => ({ input: relative(graph.root, m.path), path: publicOutput(file.path), artifact: file,
			loader: (["js", "html", "css"] satisfies Loader[])[i], isEntry: true }));
		const included = new Set<Module>();
		function includeAssets(n: Module): void {
			if (included.has(n)) return;
			included.add(n);
			if (n.asset) items.push({ input: relative(graph.root, n.path), path: publicOutput(n.asset.path),
				loader: n.loader, isEntry: false, artifact: n.asset });
			for (const l of [...n.links, ...n.webLinks, ...n.requests]) if (l?.node) includeAssets(l.node);
		}
		includeAssets(m);
		m.parsed = generated(q(htmlManifest(publicOutput(page.path), items)));
	}
	const pageScripts = new Set(pages.values());
	for (const [m, chunk] of chunks) if (!pageScripts.has(m)) {
		outputs.push(...emit(graph, m, meta));
		const sheet = stylesheet(m, styles(m), chunk.template);
		if (sheet) outputs.push(sheet);
	}
	for (const root of roots) if (root.loader === "css") outputs.push(stylesheet(root, [root], options.entryName)!);
	outputs.push(...pageOutputs);
	for (const file of graph.assets.values()) outputs.push(file);
	const emitted = new Set<string>();
	for (const file of outputs) {
		if (emitted.has(file.path)) graph.logs.push(diagnostic(`Multiple files share the same output path ${q(file.path)}`));
		emitted.add(file.path);
	}
	return outputs;
}

export async function bundle(options: Options, plugins?: BuildPlugins): Promise<BuildOutput> {
	const entries = options.entrypoints.map((entry) => entry.startsWith("file:") ? fileURLToPath(entry) : resolve(entry));
	const graph = new Graph(options, rootOf(entries, options.root), plugins);
	const metabuild: BuildMetafile | undefined = options.metafile ? { inputs: Object.create(null), outputs: Object.create(null) } : undefined;
	const roots = new Set<Module>();
	const entryLinks = options.entrypoints.map((entry) => graph.request(entry, "entry-point-build"));
	await graph.drain();
	for (const link of entryLinks) if (link.node) roots.add(link.node);
	if (options.splitting && options.format !== "esm") graph.logs.push(diagnostic('Code splitting is currently only supported when format is set to "esm"'));
	let outputs: BuildArtifact[] = [];
	if (!graph.logs.length) {
		while (hasPrefixCollision(graph.nodes.values(), graph.prefix)) graph.prefix += "$";
		try { outputs = linkGraph(graph, roots, metabuild); }
		catch (error) { graph.logs.push(diagnostic(error instanceof Error ? error.message : String(error))); }
		if (metabuild) for (const m of graph.nodes.values()) {
			const input: BuildMetafile["inputs"][string] = { bytes: m.size, imports: m.imports };
			if (Object.hasOwn(codeLoaders, m.loader)) input.format = m.parsed.cjs ? "cjs" : "esm";
			metabuild.inputs[display(m.path)] = input;
		}
	}
	if (!graph.logs.length && options.compile) {
		try { outputs = compileExecutable(options, outputs); }
		catch (error) { graph.logs.push(diagnostic(error instanceof Error ? error.message : String(error))); }
	} else if (!graph.logs.length && options.outdir) {
		for (const file of outputs) {
			try {
				mkdirSync(dirname(file.path), { recursive: true });
				writeFileSync(file.path, blobBytesSync(blobInternal(file)!)!);
			}
			catch (error) { graph.logs.push(diagnostic(`Could not write ${q(file.path)}: ${error instanceof Error ? error.message : String(error)}`)); }
		}
	}
	const success = graph.logs.length === 0;
	const result: BuildOutput = { outputs: success ? outputs : [], success, logs: graph.logs };
	if (metabuild && success) result.metafile = metabuild;
	await plugins?.end(result);
	if (!success && options.throw !== false) throw new AggregateError(graph.logs, "Bundle failed");
	return result;
}
