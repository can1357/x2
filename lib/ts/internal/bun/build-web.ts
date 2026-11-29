import { Buffer } from "node:buffer";
import { blobBytesSync, blobInternal } from "internal:blob";
import { buildContentHash } from "internal:bun/hash";
import { prepareCSS } from "internal:transpiler";
import type { Options } from "internal:bun/build";
import type { BuildArtifact, Loader } from "internal:bun/build-artifact";
import { parseHTML, type HTMLData } from "internal:bun/build-web-html";
export { renderHTML } from "internal:bun/build-web-html";

type Minify = Options["minify"];
export interface WebRef {
	path: string; original: string; suffix: string; external: boolean;
	kind: "import-rule" | "url-token" | "import-statement";
	line: number; column: number;
}
interface DocumentBase { path: string; text: string; refs: WebRef[] }
export type WebDocument = (DocumentBase & { loader: "html"; html: HTMLData }) | (DocumentBase & { loader: "css"; css: CSSData });
type CSSDoc = Extract<WebDocument, { loader: "css" }>;
type Conditions = [layer: string | null, supports: string | null, media: string | null];
type Compose = [kind: "local" | "global", name: string] | [kind: "import", name: string, path: string];
type Classes = Record<string, [name: string, composes: Compose[]]>;
type NativeSheet = [code: string, imports: [string, number, number, ...Conditions][], urls: [string, number, number][], classes: Classes];
interface Rule { ref: number; url: string; conditions: Conditions | null }
interface CSSData {
	code: string; compact: boolean; rules: Rule[]; urls: number[]; classes: Classes; composeRefs: Map<string, number>;
}

// URL schemes, protocol-relative URLs and document fragments are already resolved by the browser.
function reference(refs: WebRef[], kind: WebRef["kind"], original: string, line: number, column: number): number {
	if (!original) return -1;
	if (/^(?:[a-z][a-z\d+.\-]*:|\/\/|[?#])/i.test(original)) {
		return refs.push({ path: original, original, suffix: "", external: true, kind, line, column }) - 1;
	}
	const end = original.search(/[?#]/);
	let path = end < 0 ? original : original.slice(0, end);
	if (!path.startsWith("/") && !path.startsWith("./") && !path.startsWith("../")) path = `./${path}`;
	return refs.push({ path, original, suffix: end < 0 ? "" : original.slice(end), external: false, kind, line, column }) - 1;
}

function compactCSS(minify: Minify): boolean {
	return minify === true || !!(minify && (minify.whitespace || minify.syntax || minify.identifiers));
}

export function parseWeb(loader: "css" | "html", text: string, path = "", minify?: Minify): WebDocument {
	const refs: WebRef[] = [];
	if (loader === "html") return { loader, text, path, refs, html: parseHTML(text, (kind, url, line, column) => reference(refs, kind, url, line, column)) };
	const compact = compactCSS(minify);
	const [code, imports, urls, classes]: NativeSheet = JSON.parse(prepareCSS(text, path, compact, null));
	const rules: Rule[] = [];
	for (const [url, line, column, layer, supports, media] of imports) {
		rules.push({ ref: reference(refs, "import-rule", url, line, column), url,
			conditions: layer !== null || supports !== null || media !== null ? [layer, supports, media] : null });
	}
	const indexes = urls.map(([url, line, column]) => reference(refs, "url-token", url, line, column));
	const composeRefs = new Map<string, number>();
	for (const key in classes) if (Object.hasOwn(classes, key)) for (const r of classes[key][1]) {
		if (r[0] !== "import" || composeRefs.has(r[2])) continue;
		const ref = reference(refs, "import-rule", r[2], 1, 1);
		composeRefs.set(r[2], ref);
		rules.push({ ref, url: r[2], conditions: null });
	}
	return { loader, text, path, refs, css: { code, compact, rules, urls: indexes, classes, composeRefs } };
}

export function cssExports(doc: WebDocument, child: (doc: WebDocument, index: number) => WebDocument | undefined): Record<string, string> {
	const result: Record<string, string> = Object.create(null);
	if (doc.loader !== "css") return result;
	const locals = new Map<CSSDoc, Map<string, string>>();
	function collect(m: CSSDoc, name: string, names: Set<string>, active: Set<string>) {
		const item = m.css.classes[name];
		if (!Object.hasOwn(m.css.classes, name)) throw new Error(`Class ${JSON.stringify(name)} not found in ${m.path}`);
		const [scoped, composes] = item;
		if (active.has(scoped) || names.has(scoped)) return;
		active.add(scoped);
		for (const composition of composes) {
			const [kind, value] = composition;
			if (kind === "global") names.add(value);
			else if (kind === "local") {
				let lookup = locals.get(m);
				if (!lookup) {
					lookup = new Map();
					for (const k in m.css.classes) if (Object.hasOwn(m.css.classes, k)) lookup.set(m.css.classes[k][0], k);
					locals.set(m, lookup);
				}
				const local = lookup.get(value);
				if (local === undefined) throw new Error(`Unknown composed class ${value} in ${m.path}`);
				collect(m, local, names, active);
			} else if (composition[0] === "import") {
				const path = composition[2];
				const target = child(m, m.css.composeRefs.get(path)!);
				if (target?.loader !== "css") throw new Error(`Cannot compose class ${value} from ${path}`);
				collect(target, value, names, active);
			}
		}
		active.delete(scoped);
		names.add(scoped);
	}
	for (const key in doc.css.classes) if (Object.hasOwn(doc.css.classes, key)) {
		const names = new Set<string>();
		collect(doc, key, names, new Set());
		result[key] = [...names].join(" ");
	}
	return result;
}

type ResolveCSS = (doc: WebDocument, index: number) => WebDocument | string | undefined;
function sheetText(doc: CSSDoc, resolve: ResolveCSS, compact: boolean): string {
	const css = doc.css;
	let replacements: (string | null)[] | undefined;
	for (let i = 0; i < css.urls.length; i++) {
		const index = css.urls[i];
		if (index < 0) continue;
		const value = resolve(doc, index);
		if (typeof value !== "string") continue;
		replacements ??= new Array(css.urls.length).fill(null);
		replacements[i] = value + doc.refs[index].suffix;
	}
	if (!replacements && compact === css.compact) return css.code.trimEnd();
	return prepareCSS(doc.text, doc.path, compact, JSON.stringify(replacements ?? new Array(css.urls.length).fill(null))).trimEnd();
}

function wrap(text: string, conditions: Conditions[], compact: boolean): string {
	function block(heading: string) {
		text = compact ? `${heading}{${text}}` : `${heading} {\n${text.replace(/^.+/gm, line => `  ${line}`)}\n}`;
	}
	for (let i = conditions.length - 1; i >= 0; i--) {
		const [layer, supports, media] = conditions[i];
		if (layer !== null) block(layer ? `@layer ${layer}` : "@layer");
		if (supports) block(`@supports ${supports}`);
		if (media) block(`@media ${media}`);
	}
	return text;
}

function cssString(value: string): string {
	return `"${value.replace(/["\\\x00-\x1f\x7f]/g, c => c === '"' || c === "\\" ? `\\${c}` : `\\${c.charCodeAt(0).toString(16)} `)}"`;
}
function importRule(url: string, chain: Conditions[]): string {
	let rule = `@import ${cssString(url)}`;
	for (let i = chain.length - 1; i >= 0; i--) {
		const [layer, supports, media] = chain[i];
		if (layer !== null) rule += layer ? ` layer(${layer})` : " layer";
		if (supports) rule += ` supports(${supports})`;
		if (media) rule += ` ${media}`;
		if (i) rule = `@import "data:text/css;base64,${Buffer.from(rule + ";").toString("base64")}"`;
	}
	return rule + ";";
}

export function renderCSS(roots: readonly WebDocument[], resolve: ResolveCSS, minify?: Minify): string {
	const compact = compactCSS(minify);
	const labels = !(minify === true || (minify && minify.whitespace));
	const imports: string[] = [], blocks: string[] = [];
	const active = new Set<CSSDoc>();
	const visited = new Map<CSSDoc, Set<string>>();
	// Last import wins in the cascade. Traverse backwards to skip duplicate subtrees,
	// except for layers, whose first occurrence fixes their position in the cascade.
	function visit(doc: CSSDoc, chain: Conditions[]) {
		if (active.has(doc)) return;
		const key = JSON.stringify(chain);
		if (!chain.some(([layer]) => layer !== null) && !/@layer\b/i.test(doc.text)) {
			let seen = visited.get(doc);
			if (!seen) { seen = new Set(); visited.set(doc, seen); }
			if (seen.has(key)) return;
			seen.add(key);
		}
		active.add(doc);
		let code = wrap(sheetText(doc, resolve, compact), chain, compact);
		if (labels && doc.path) code = `/* ${doc.path.replaceAll("*/", "* /")} */\n${code}`;
		if (code) blocks.push(code);
		for (let i = doc.css.rules.length - 1; i >= 0; i--) {
			const rule = doc.css.rules[i];
			const target = rule.ref < 0 ? undefined : resolve(doc, rule.ref);
			const stack = rule.conditions ? [...chain, rule.conditions] : chain;
			if (typeof target === "object" && target.loader === "css") visit(target, stack);
			else if (!doc.css.composeRefs.has(rule.url)) imports.push(importRule(typeof target === "string" ? target : rule.url, stack));
		}
		active.delete(doc);
	}
	for (let i = roots.length - 1; i >= 0; i--) { const root = roots[i]; if (root.loader === "css") visit(root, []); }
	const separator = !compact ? "\n\n" : labels ? "\n" : "";
	const result = [...imports.reverse(), ...blocks.reverse()].join(separator);
	return result ? `${result}\n` : "";
}

interface ManifestInput { input: string; path: string; loader: Loader; isEntry: boolean; artifact: BuildArtifact }
export function htmlManifest(index: string, files: readonly ManifestInput[]) {
	return { index, files: files.map(({ input, path, loader, isEntry, artifact }) => {
		const hash = buildContentHash(blobBytesSync(blobInternal(artifact)!)!);
		const bytes = Buffer.allocUnsafe(8);
		bytes.writeBigUInt64LE(hash);
		return { ...(input ? { input } : {}), path, loader, isEntry, headers: { etag: bytes.toString("base64url"), "content-type": artifact.type } };
	}) };
}
