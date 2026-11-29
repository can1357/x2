import type { WebDocument, WebRef } from "internal:bun/build-web";
import type { Options } from "internal:bun/build";

interface Span { start: number; end: number; ref: number; tagStart?: number; tagEnd?: number }
export interface HTMLData { spans: Span[]; insert: number }
type Ref = (kind: WebRef["kind"], url: string, line: number, column: number) => number;
interface Attribute { name: string; value: string; start: number; end: number }
const whitespace = /[\t\n\f\r ]/;
const tagName = /[a-z]/i;
const rawText = { script: true, style: true, title: true, textarea: true, xmp: true, iframe: true, noembed: true, noframes: true, noscript: true };
const relevant = { script: true, link: true, img: true, source: true, video: true, audio: true };
const assetAs = { font: true, image: true, video: true, audio: true };

export function parseHTML(text: string, ref: Ref): HTMLData {
	const spans: Span[] = [];
	let insert = text.length;
	let line = 1, lineStart = 0, newline = text.indexOf("\n");
	const n = text.length;
	for (let pos = 0; pos < n;) {
		const start = text.indexOf("<", pos);
		if (start < 0) break;
		pos = start + 1;
		if (text.startsWith("!--", pos)) {
			const close = /--!?>/g;
			close.lastIndex = pos + 3;
			pos = close.exec(text) ? close.lastIndex : n;
			continue;
		}
		if (text[pos] === "!" || text[pos] === "?") {
			const end = text.indexOf(">", pos + 1);
			pos = end < 0 ? n : end + 1;
			continue;
		}
		const closing = text[pos] === "/";
		if (closing) pos++;
		if (pos >= n || !tagName.test(text[pos])) continue;
		const tagStart = pos;
		while (pos < n && !whitespace.test(text[pos]) && text[pos] !== "/" && text[pos] !== ">") pos++;
		const tag = text.slice(tagStart, pos).toLowerCase();
		// Only allocate and retain attribute values for tags the bundler follows.
		const attrs: Map<string, Attribute> | undefined = !closing && Object.hasOwn(relevant, tag) ? new Map() : undefined;
		while (pos < n && text[pos] !== ">") {
			if (whitespace.test(text[pos]) || text[pos] === "/") { pos++; continue; }
			const key = pos++;
			while (pos < n && !whitespace.test(text[pos]) && text[pos] !== "=" && text[pos] !== "/" && text[pos] !== ">") pos++;
			const name = attrs ? text.slice(key, pos).toLowerCase() : "";
			while (pos < n && whitespace.test(text[pos])) pos++;
			let value = "", left = pos;
			if (text[pos] === "=") {
				pos++;
				while (pos < n && whitespace.test(text[pos])) pos++;
				left = pos;
				const quote = text[pos];
				if (quote === '"' || quote === "'") {
					const end = text.indexOf(quote, ++pos);
					if (end < 0) { pos = n; break; }
					if (attrs) value = text.slice(pos, end);
					pos = end + 1;
				} else {
					while (pos < n && !whitespace.test(text[pos]) && text[pos] !== ">") pos++;
					if (attrs) value = text.slice(left, pos);
				}
			}
			if (attrs && !attrs.has(name)) attrs.set(name, { name, value, start: left, end: pos });
		}
		if (pos >= n) break;
		pos++;
		if (closing) {
			if (insert === n && (tag === "head" || tag === "body" || tag === "html")) insert = start;
			continue;
		}
		if (tag === "plaintext") break;
		if (Object.hasOwn(rawText, tag)) {
			// In raw text '<', a quoted '<img src>' or '</scripture>' is not markup.
			const end = new RegExp(`</${tag}(?=[\\t\\n\\f\\r />])[^>]*>`, "ig");
			end.lastIndex = pos;
			pos = end.exec(text) ? end.lastIndex : n;
		}
		if (!attrs) continue;
		for (const attr of attrs.values()) {
			if (!attr.value) continue;
			let kind: WebRef["kind"];
			if (tag === "script" && attr.name === "src") kind = "import-statement";
			else if (tag === "link" && attr.name === "href") {
				const rel = attrs.get("rel")?.value.toLowerCase();
				const as = attrs.get("as")?.value.toLowerCase() ?? "";
				if (rel === "stylesheet" || as === "style") kind = "import-rule";
				else if (as === "worker") kind = "import-statement";
				else if (rel === "manifest" || rel === "icon" || rel === "apple-touch-icon" || Object.hasOwn(assetAs, as) || attrs.get("type")?.value.startsWith("font/")) kind = "url-token";
				else continue;
			} else if ((attr.name === "src" && (tag === "img" || tag === "source" || tag === "audio" || tag === "video")) ||
				(attr.name === "srcset" && (tag === "img" || tag === "source")) || (attr.name === "poster" && tag === "video")) {
				kind = "url-token";
			} else continue;
			while (newline >= 0 && newline < attr.start) { line++; lineStart = newline + 1; newline = text.indexOf("\n", lineStart); }
			const index = ref(kind, attr.value, line, attr.start - lineStart + 1);
			if (index < 0) continue;
			const span: Span = { start: attr.start, end: attr.end, ref: index };
			if (kind !== "url-token") { span.tagStart = start; span.tagEnd = pos; }
			spans.push(span);
		}
	}
	return { spans, insert };
}

interface Chunks { js?: string; css?: string; preloads?: readonly string[] }
function attribute(value: string): string { return value.replaceAll("&", "&amp;").replaceAll('"', "&quot;"); }
export function renderHTML(doc: WebDocument, asset: (index: number) => string | undefined, chunks: Chunks, _minify?: Options["minify"]): string {
	if (doc.loader !== "html") throw new Error("Expected an HTML document");
	const { spans, insert } = doc.html;
	let tags = chunks.css ? `<link rel="stylesheet" crossorigin href="${attribute(chunks.css)}">` : "";
	if (chunks.js) tags += `<script type="module" crossorigin src="${attribute(chunks.js)}"></script>`;
	for (const path of chunks.preloads ?? []) tags += `<link rel="modulepreload" crossorigin href="${attribute(path)}">`;
	const parts: string[] = [];
	let previous = 0;
	for (const span of spans) {
		const value = asset(span.ref);
		if (value === undefined) continue;
		const bundled = span.tagStart !== undefined && (value === chunks.js || value === chunks.css);
		const start = bundled ? span.tagStart! : span.start;
		if (tags && insert <= start) { parts.push(doc.text.slice(previous, insert), tags); tags = ""; previous = insert; }
		parts.push(doc.text.slice(previous, start));
		if (!bundled) parts.push(`"${attribute(value + doc.refs[span.ref].suffix)}"`);
		previous = bundled ? span.tagEnd! : span.end;
	}
	if (tags) { parts.push(doc.text.slice(previous, insert), tags); previous = insert; }
	parts.push(doc.text.slice(previous));
	const html = parts.join("");
	return html.endsWith("\n") ? html : `${html}\n`;
}
