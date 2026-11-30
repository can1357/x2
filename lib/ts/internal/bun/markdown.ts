// Bun.markdown renderers share the CommonMark/GFM event stream from vendored MD4C.
import { Buffer } from "node:buffer";
import type * as FileSystem from "node:fs";
import type * as Path from "node:path";
import { builtin } from "internal:modules";
import { parse, withInput as withPinnedInput } from "internal:markdown-native";
import { stringWidth, wrapAnsi } from "internal:bun/display";
import { invalidArguments } from "internal:bun/errors";
import type * as Syntax from "internal:bun/print-error";
import { decodeUtf8, isAnyArrayBuffer, setLength } from "internal:webstreams/util";
import { ArrayPrototypeConcat, ArrayPrototypeFilter, SafeSetOf, SetValues } from "internal:primordials";

interface ParserOptions {
	tables?: boolean;
	strikethrough?: boolean;
	tasklists?: boolean;
	autolinks?: boolean | { url?: boolean; www?: boolean; email?: boolean };
	headings?: boolean | { ids?: boolean; autolink?: boolean };
	hardSoftBreaks?: boolean;
	wikiLinks?: boolean;
	underline?: boolean;
	latexMath?: boolean;
	collapseWhitespace?: boolean;
	permissiveAtxHeaders?: boolean;
	noIndentedCodeBlocks?: boolean;
	noHtmlBlocks?: boolean;
	noHtmlSpans?: boolean;
	tagFilter?: boolean;
}
interface ReactOptions extends ParserOptions { reactVersion?: number }
interface AnsiTheme { colors?: boolean; columns?: number; hyperlinks?: boolean; light?: boolean; kittyGraphics?: boolean }
type Input = string | ArrayBufferLike | ArrayBufferView;
type List = { ordered: boolean; start?: number; depth: number };
type Alignment = "left" | "center" | "right";
type Callback<M = never> = (children: string, meta: M) => string | null | undefined;
interface Callbacks {
	heading?: Callback<{ level: number; id?: string }>;
	paragraph?: Callback;
	blockquote?: Callback;
	code?: Callback<{ language?: string }>;
	list?: Callback<List>;
	listItem?: Callback<List & { index: number; checked?: boolean }>;
	hr?: Callback;
	table?: Callback;
	thead?: Callback;
	tbody?: Callback;
	tr?: Callback;
	th?: Callback<{ align?: Alignment }>;
	td?: Callback<{ align?: Alignment }>;
	html?: Callback;
	strong?: Callback;
	emphasis?: Callback;
	link?: Callback<{ href: string; title?: string }>;
	image?: Callback<{ src: string; title?: string }>;
	codespan?: Callback;
	strikethrough?: Callback;
	text?: Callback;
}
interface Element {
	$$typeof: symbol;
	type: unknown;
	key: null;
	ref: null;
	props: Record<string, unknown>;
}
type ReactChild = string | Element;
type Configuration = { flags: number; ids: boolean; autolinkHeadings: boolean; tagFilter: boolean };

// Mirrors the MD4C enums and the compact bridge in vendor/md4c/x2_markdown.c.
const DOC = 0, QUOTE = 1, UL = 2, OL = 3, LI = 4, HR = 5, HEADING = 6, CODE = 7, HTML = 8, P = 9;
const TABLE = 10, THEAD = 11, TBODY = 12, TR = 13, TH = 14, TD = 15;
const EM = 32, STRONG = 33, A = 34, IMG = 35, CODE_SPAN = 36, DEL = 38, MATH = 39, MATH_DISPLAY = 40, WIKI = 41, U = 42;
const CLOSE = 64, TEXT = 80, NULL_CHAR = 81, BR = 82, SOFT_BR = 83, TEXT_CODE = 85, RAW = 86;
const defaultFlags = 0xb00;
const ansiFlags = defaultFlags | 0x40c | 0x7000;
const optionFlags: readonly [string, string, number][] = [
	["collapseWhitespace", "collapse_whitespace", 0x1], ["permissiveAtxHeaders", "permissive_atx_headers", 0x2],
	["noIndentedCodeBlocks", "no_indented_code_blocks", 0x10], ["noHtmlBlocks", "no_html_blocks", 0x20],
	["noHtmlSpans", "no_html_spans", 0x40], ["tables", "tables", 0x100], ["strikethrough", "strikethrough", 0x200],
	["tasklists", "tasklists", 0x800], ["latexMath", "latex_math", 0x1000], ["wikiLinks", "wiki_links", 0x2000],
	["underline", "underline", 0x4000], ["hardSoftBreaks", "hard_soft_breaks", 0x8000],
];

function object(value: unknown): object | undefined {
	return value !== null && (typeof value === "object" || typeof value === "function") ? value : undefined;
}

function options(input: unknown): Configuration {
	let flags = defaultFlags;
	const opt = object(input);
	let ids = false, autolinkHeadings = false, tagFilter = false;
	if (opt !== undefined) {
		const autolinks = Reflect.get(opt, "autolinks");
		if (autolinks === true) flags |= 0x40c;
		else {
			const kinds = object(autolinks);
			if (kinds !== undefined) {
				if (Reflect.get(kinds, "url")) flags |= 0x4;
				if (Reflect.get(kinds, "email")) flags |= 0x8;
				if (Reflect.get(kinds, "www")) flags |= 0x400;
			}
		}
		const headings = Reflect.get(opt, "headings");
		const kinds = object(headings);
		ids = headings === true || (kinds !== undefined && Boolean(Reflect.get(kinds, "ids")));
		autolinkHeadings = headings === true || (kinds !== undefined && Boolean(Reflect.get(kinds, "autolink")));
		tagFilter = Boolean(Reflect.get(opt, "tagFilter") ?? Reflect.get(opt, "tag_filter"));
		for (const [camel, snake, flag] of optionFlags) {
			const value = Reflect.get(opt, camel) ?? (camel === snake ? undefined : Reflect.get(opt, snake));
			if (value != null) flags = value ? flags | flag : flags & ~flag;
		}
	}
	return { flags, ids, autolinkHeadings, tagFilter };
}

interface Attribute { raw: string; decoded: string }
const emptyAttribute: Attribute = { raw: "", decoded: "" };
interface Cell { text: string; align?: Alignment }
interface Frame<T> {
	tag: number;
	parts: T[];
	arg: number;
	start: number;
	index: number;
	depth: number;
	autolink: boolean;
	autolinkText?: string;
	codeText?: string[];
	attr: Attribute;
	title: Attribute;
	id?: string;
	insideImage: boolean;
	cells?: Cell[];
	rows?: Cell[][];
}
interface Renderer<T> {
	text(frame: Frame<T>, kind: number, value: string): void;
	leave(frame: Frame<T>, parent: Frame<T>, list: Frame<T> | undefined): void;
}

function frame<T>(tag: number, depth: number, insideImage: boolean): Frame<T> {
	return { tag, parts: [], arg: 0, start: 0, index: 0, depth, autolink: false, attr: emptyAttribute, title: emptyAttribute, insideImage };
}

function withInput<T>(input: Input, render: (source: Input) => T): T {
	if (typeof input === "string") return render(input);
	if (!ArrayBuffer.isView(input) && !isAnyArrayBuffer(input)) {
		throw invalidArguments("Expected a string or buffer to render");
	}
	return withPinnedInput(input, render);
}

function parseMarkdown<T>(source: Input, config: Configuration, renderer: Renderer<T>): T[] {
	const bytes: Uint8Array = parse(source, config.flags);
	const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
	let offset = 0;
	const u32 = (): number => {
		const value = view.getUint32(offset, true);
		offset += 4;
		return value;
	};
	const string = (): string => {
		const length = u32();
		if (length === 0) return "";
		const result = decodeUtf8(bytes.subarray(offset, offset + length), false);
		offset += length;
		return result;
	};
	const attr = (): Attribute => {
		const raw = string();
		let decoded = "";
		for (let kind; (kind = bytes[offset++]);) {
			const value = string();
			decoded += kind === 2 ? string() || value : value;
		}
		return { raw, decoded };
	};
	const root = frame<T>(DOC, 0, false);
	const stack = [root];
	const lists: Frame<T>[] = [];
	const seen = config.ids ? new Map<string, number>() : undefined;
	let heading: string[] | undefined;
	// The first and final parser events delimit the document itself.
	if (bytes.length === 0) return root.parts;
	offset++;
	while (offset < bytes.length - 1) {
		const kind = bytes[offset++];
		const top = stack[stack.length - 1];
		if (kind >= TEXT) {
			let value = string();
			if (kind === NULL_CHAR) value = "�";
			if (heading !== undefined && kind !== RAW) heading.push(kind === BR || kind === SOFT_BR ? " " : value);
			if (top.autolink) top.autolinkText = (top.autolinkText ?? "") + value;
			if (top.tag === CODE_SPAN) (top.codeText ??= []).push(value);
			else renderer.text(top, kind, value);
		} else if (kind === CLOSE) {
			if (top.codeText !== undefined) renderer.text(top, TEXT_CODE, top.codeText.join(""));
			stack.pop();
			if (top.tag === UL || top.tag === OL) lists.pop();
			if (top.tag === HEADING && seen !== undefined && heading !== undefined) {
				const base = heading.join("").replace(/[^a-zA-Z0-9 -]+/g, "").toLowerCase().replace(/[ -]+/g, "-").replace(/^-|-$/g, "");
				const count = seen.get(base);
				seen.set(base, count === undefined ? 0 : count + 1);
				top.id = count === undefined ? base : `${base}-${count + 1}`;
				heading = undefined;
			}
			renderer.leave(top, stack[stack.length - 1], lists[lists.length - 1]);
		} else {
			const child = frame<T>(kind, lists.length, top.tag === IMG || top.insideImage);
			switch (kind) {
				case UL: case OL:
					offset++; // MD4C already suppresses paragraph events for tight list items.
					if (kind === OL) child.start = u32();
					lists.push(child);
					break;
				case LI:
					child.index = top.index++;
					child.depth--;
					child.arg = bytes[offset++];
					break;
				case HEADING:
					child.arg = bytes[offset++];
					if (seen !== undefined) heading = [];
					break;
				case TH: case TD: child.arg = bytes[offset++]; break;
				case A: child.autolink = bytes[offset++] !== 0;
					// Both links and images carry two attributes.
				case IMG: child.attr = attr(); child.title = attr(); break;
				case CODE: case WIKI: child.attr = attr(); break;
			}
			stack.push(child);
		}
	}
	return root.parts;
}

const openTags = ["", "blockquote", "ul", "ol", "li", "hr", "", "pre", "html", "p", "table", "thead", "tbody", "tr", "th", "td"];
const spanTags = ["em", "strong", "a", "img", "code", "", "del", "math", "math", "a", "u"];
const alignment: (Alignment | undefined)[] = [undefined, "left", "center", "right"];

function tagName(item: Frame<unknown>): string {
	return item.tag === HEADING ? `h${item.arg}` : item.tag < 32 ? openTags[item.tag] : spanTags[item.tag - 32];
}

function hrefAttribute(node: Frame<unknown>, userValue: boolean): string {
	let href = userValue || node.autolink ? node.attr.raw : node.attr.decoded;
	if (userValue && node.autolink &&
		(href.startsWith("http://www.") || href.startsWith("mailto:")) && node.autolinkText === href.slice(7)) {
		href = href.slice(7);
	}
	return href;
}

const htmlEscape: Record<string, string> = { "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" };
const escape = (text: string): string => text.replace(/[&<>\"]/g, char => htmlEscape[char]);
const filterTag = /<(?=\/?(?:title|textarea|style|xmp|iframe|noembed|noframes|script|plaintext)(?:[\s/>]|$))/gi;
function url(text: string): string {
	return text.replace(/[^a-zA-Z0-9\-._~:/?#@!$()*+,;=%]/gu, char => char === "&" ? "&amp;" : char === "'" ? "&#x27;" : encodeURIComponent(char));
}

function writeBlock(parent: Frame<string>, value: string): void {
	const last = parent.parts[parent.parts.length - 1];
	if (last !== undefined && last !== "" && !last.endsWith("\n")) parent.parts.push("\n");
	else if (parent.parts.length === 0 && parent.tag === LI) parent.parts.push("\n");
	parent.parts.push(value);
}

function html(input: Input, settings?: ParserOptions): string {
	return withInput(input, source => renderHtml(source, settings));
}

function renderHtml(input: Input, settings: ParserOptions | undefined): string {
	const config = options(settings);
	return parseMarkdown<string>(input, config, {
		text(item, kind, text) {
			const image = item.tag === IMG || item.insideImage;
			if (kind === BR || kind === SOFT_BR) item.parts.push(image ? " " : kind === BR ? "<br />\n" : "\n");
			else if (kind === RAW && !image) item.parts.push(config.tagFilter ? text.replace(filterTag, "&lt;") : text);
			else item.parts.push(escape(kind === TEXT_CODE && item.tag === CODE_SPAN ? text.replaceAll("\n", " ") : text));
		},
		leave(item, parent) {
			let body = item.parts.join("");
			if (item.insideImage) {
				parent.parts.push(body);
				return;
			}
			const tag = tagName(item);
			const title = item.title.decoded ? ` title="${escape(item.title.decoded)}"` : "";
			switch (item.tag) {
				case A: parent.parts.push(`<a href="${url(hrefAttribute(item, false))}"${title}>${body}</a>`); return;
				case IMG: parent.parts.push(`<img src="${url(item.attr.decoded)}" alt="${body}"${title} />`); return;
				case WIKI: parent.parts.push(`<x-wikilink data-target="${escape(item.attr.raw)}">${body}</x-wikilink>`); return;
				case MATH: case MATH_DISPLAY:
					parent.parts.push(`<x-equation${item.tag === MATH_DISPLAY ? ' type="display"' : ""}>${body}</x-equation>`);
					return;
				case HR: writeBlock(parent, "<hr />\n"); return;
				case HTML: writeBlock(parent, body); return;
				case HEADING: {
					const id = item.id === undefined ? "" : ` id="${item.id}"`;
					if (item.id !== undefined && config.autolinkHeadings) body = `<a href="#${item.id}">${body}</a>`;
					writeBlock(parent, `<${tag}${id}>${body}</${tag}>\n`);
					return;
				}
				case CODE: {
					const language = item.attr.decoded ? ` class="language-${escape(item.attr.decoded)}"` : "";
					writeBlock(parent, `<pre><code${language}>${body}</code></pre>\n`);
					return;
				}
				case UL: case OL: {
					const start = item.tag === OL && item.start !== 1 ? ` start="${item.start}"` : "";
					writeBlock(parent, `<${tag}${start}>\n${body}</${tag}>\n`);
					return;
				}
				case LI: {
					const checked = item.arg === 2 ? " checked" : "";
					const task = item.arg ? ` class="task-list-item"><input type="checkbox" class="task-list-item-checkbox" disabled${checked}>` : ">";
					parent.parts.push(`<li${task}${body}</li>\n`);
					return;
				}
				case QUOTE: case TABLE: writeBlock(parent, `<${tag}>\n${body}</${tag}>\n`); return;
				case P: writeBlock(parent, `<p>${body}</p>\n`); return;
				case THEAD: case TBODY: parent.parts.push(`<${tag}>\n${body}</${tag}>\n`); return;
				case TR: parent.parts.push(`<tr>${body}</tr>\n`); return;
				case TH: case TD: {
					const align = alignment[item.arg];
					parent.parts.push(`<${tag}${align ? ` align="${align}"` : ""}>${body}</${tag}>`);
					return;
				}
				default: parent.parts.push(`<${tag}>${body}</${tag}>`);
			}
		},
	}).join("");
}

const blockCallbacks = ["", "blockquote", "list", "list", "listItem", "hr", "heading", "code", "html", "paragraph", "table", "thead", "tbody", "tr", "th", "td"];
const spanCallbacks = ["emphasis", "strong", "link", "image", "codespan", "", "strikethrough"];
const callbackNames = SetValues(SafeSetOf(ArrayPrototypeFilter(ArrayPrototypeConcat(blockCallbacks, spanCallbacks, ["text"]), Boolean)));
const componentNames = SetValues(
	SafeSetOf(ArrayPrototypeFilter(ArrayPrototypeConcat(openTags, spanTags, ["h1", "h2", "h3", "h4", "h5", "h6", "br"]), Boolean)),
);

function pick(value: unknown, keys: readonly string[], accept: (value: unknown) => boolean): Record<string, unknown> {
	const picked: Record<string, unknown> = Object.create(null);
	const target = object(value);
	if (target !== undefined) {
		for (const key of keys) {
			const candidate: unknown = Reflect.get(target, key);
			if (accept(candidate)) picked[key] = candidate;
		}
	}
	return picked;
}

function callbackMeta(item: Frame<string>, list: Frame<string> | undefined): object | undefined {
	switch (item.tag) {
		case HEADING: return item.id === undefined ? { level: item.arg } : { level: item.arg, id: item.id };
		case CODE: return item.attr.raw ? { language: item.attr.raw } : undefined;
		case UL: case OL: return { ordered: item.tag === OL, start: item.tag === OL ? item.start : undefined, depth: item.depth };
		case LI: return { index: item.index, depth: item.depth, ordered: list?.tag === OL, start: list?.tag === OL ? list.start : undefined, checked: item.arg === 0 ? undefined : item.arg === 2 };
		case TH: case TD: return { align: alignment[item.arg] };
		case A: return { href: hrefAttribute(item, true), title: item.title.raw || undefined };
		case IMG: return item.title.raw ? { src: item.attr.raw, title: item.title.raw } : { src: item.attr.raw };
		default: return undefined;
	}
}

function render(input: Input, callbacks?: Callbacks, settings?: ParserOptions): string {
	return withInput(input, source => renderCallbacks(source, callbacks, settings));
}

function renderCallbacks(input: Input, callbacks: Callbacks | undefined, settings: ParserOptions | undefined): string {
	const config = options(settings);
	const registered = pick(callbacks, callbackNames, value => typeof value === "function");
	const textCallback = registered.text;
	return parseMarkdown<string>(input, config, {
		text(item, kind, text) {
			if (typeof textCallback !== "function" || kind === BR || kind === SOFT_BR || kind === NULL_CHAR) item.parts.push(text);
			else {
				const value: unknown = textCallback(text);
				if (value != null) item.parts.push(`${value}`);
			}
		},
		leave(item, parent, list) {
			const name = item.tag < 32 ? blockCallbacks[item.tag] : spanCallbacks[item.tag - 32];
			const callback = registered[name];
			if (typeof callback !== "function" || item.insideImage) {
				for (const itemPart of item.parts) parent.parts.push(itemPart);
				return;
			}
			const meta = callbackMeta(item, list);
			const children = item.parts.join("");
			const value: unknown = meta === undefined ? callback(children) : callback(children, meta);
			if (value != null) parent.parts.push(`${value}`);
		},
	}).join("");
}

function react(input: Input, components?: object, settings?: ReactOptions): Element {
	return withInput(input, source => renderReact(source, components, settings));
}

function renderReact(input: Input, components: object | undefined, settings: ReactOptions | undefined): Element {
	const config = options(settings);
	const version = settings?.reactVersion;
	const $$typeof = Symbol.for(typeof version === "number" && version < 19 ? "react.element" : "react.transitional.element");
	const overrides = pick(components, componentNames, value => Boolean(value) && typeof value !== "boolean");
	const element = (type: unknown, props: Record<string, unknown>): Element => ({ $$typeof, type, key: null, ref: null, props });
	const children = parseMarkdown<ReactChild>(input, config, {
		text(item, kind, text) { item.parts.push(kind === BR && !item.insideImage && item.tag !== IMG ? element(overrides.br ?? "br", {}) : text); },
		leave(item, parent) {
			if (item.insideImage) {
				for (const itemPart of item.parts) parent.parts.push(itemPart);
				return;
			}
			const tag = tagName(item);
			const props: Record<string, unknown> = {};
			switch (item.tag) {
				case HEADING: if (item.id !== undefined) props.id = item.id; break;
				case OL: props.start = item.start; break;
				case LI: if (item.arg) props.checked = item.arg === 2; break;
				case CODE: if (item.attr.raw) props.language = item.attr.raw; break;
				case TH: case TD: if (item.arg) props.align = alignment[item.arg]; break;
				case A: case IMG:
					if (item.tag === A) props.href = hrefAttribute(item, true);
					else props.src = item.attr.raw;
					if (item.title.raw) props.title = item.title.raw;
					if (item.tag === IMG && item.parts.length) props.alt = item.parts.join("");
					break;
				case WIKI: props.target = item.attr.raw; break;
				case MATH_DISPLAY: props.display = true; break;
			}
			if (item.tag !== HR && item.tag !== IMG) props.children = item.parts;
			parent.parts.push(element(overrides[tag] ?? tag, props));
		},
	});
	return element(Symbol.for("react.fragment"), { children });
}

const esc = "\x1b";
const reset = `${esc}[0m`;
// OSC, CSI and other escape sequences from user text must not reach a terminal.
const controls = /\x1b(?:\[[^@-~]*(?:[@-~]|$)|\][^\x07\x1b]*(?:\x07|\x1b\\|$)|[^\n]?)|[\x00-\x08\x0b-\x1f\x7f-\x9f]/g;

function kittyImage(src: string): string | undefined {
	const inline = /^data:[^,]*image\/png[^,]*;base64,([A-Za-z0-9+/=]+)$/.exec(src);
	if (inline !== null) return `${esc}_Ga=T,t=d,f=100,q=2;${inline[1]}${esc}\\\n`;
	if (!src || /^(?:https?:|data:)/.test(src)) return undefined;
	try {
		const fs: typeof FileSystem = builtin("node:fs");
		const paths: typeof Path = builtin("node:path");
		const pathname = paths.resolve(decodeURIComponent(src.replace(/^file:\/\/(?:localhost(?=\/))?/, "")));
		if (fs.statSync(pathname).isFile()) {
			return `${esc}_Ga=T,t=f,f=100,q=2;${Buffer.from(pathname).toString("base64")}${esc}\\\n`;
		}
	} catch {
		// Invalid file URL, missing file or a path the caller cannot read: use the alt text.
	}
	return undefined;
}
function addLine(parent: Frame<string>, value: string, blank: boolean): void {
	const previous = parent.parts[parent.parts.length - 1];
	if (previous && !previous.endsWith("\n")) parent.parts.push("\n");
	if (previous && blank && !previous.endsWith("\n\n")) parent.parts.push("\n");
	parent.parts.push(value);
}

function terminalTable(rows: Cell[][], colors: boolean, columns: number): string {
	if (rows.length === 0) return "";
	const size = rows[0].length;
	const widths: number[] = Array(size).fill(3);
	for (const row of rows) {
		for (let i = 0; i < size; i++) widths[i] = Math.max(widths[i], stringWidth(row[i]?.text ?? ""));
	}
	if (columns) {
		const budget = Math.max(size * 3, columns - size * 3 - 1);
		let low = 3, high = widths.reduce((max, w) => Math.max(max, w), 3);
		while (low < high) {
			const mid = Math.ceil((low + high) / 2);
			if (widths.reduce((sum, w) => sum + Math.min(w, mid), 0) > budget) high = mid - 1;
			else low = mid;
		}
		let remaining = budget - widths.reduce((sum, w) => sum + Math.min(w, low), 0);
		for (let i = size - 1; i >= 0; i--) {
			if (widths[i] > low) widths[i] = low + (remaining-- > 0 ? 1 : 0);
		}
	}
	const dim = (s: string): string => colors ? `${esc}[2m${s}${reset}` : s;
	const edge = (left: string, join: string, right: string): string => dim(left + widths.map(w => (colors ? "─" : "-").repeat(w + 2)).join(join) + right) + "\n";
	const out = [colors ? edge("┌", "┬", "┐") : edge("+", "+", "+")];
	const bar = dim(colors ? "│" : "|");
	for (let row = 0; row < rows.length; row++) {
		const cells = rows[row];
		const lines = widths.map((width, col) => wrapAnsi(cells[col]?.text ?? "", width, { hard: true }).split("\n"));
		const height = lines.reduce((max, line) => Math.max(max, line.length), 1);
		for (let i = 0; i < height; i++) {
			const line = [bar];
			for (let col = 0; col < size; col++) {
				let text = lines[col][i] ?? "";
				const space = Math.max(0, widths[col] - stringWidth(text));
				const align = cells[col]?.align ?? rows[0][col]?.align;
				const left = align === "right" ? space : align === "center" ? Math.floor(space / 2) : 0;
				text = " ".repeat(left) + text;
				line.push(` ${row === 0 && colors ? `${esc}[1m${text}${reset}` : text}${" ".repeat(space - left)} ${bar}`);
			}
			out.push(line.join("") + "\n");
		}
		if (row === 0) out.push(colors ? edge("├", "┼", "┤") : edge("+", "+", "+"));
	}
	out.push(colors ? edge("└", "┴", "┘") : edge("+", "+", "+"));
	return out.join("");
}

function ansi(input: Input, theme?: AnsiTheme): string {
	return withInput(input, source => renderAnsi(source, theme));
}

function renderAnsi(input: Input, theme: AnsiTheme | undefined): string {
	const colors = theme?.colors == null || Boolean(theme.colors);
	const links = colors && Boolean(theme?.hyperlinks);
	const kitty = colors && Boolean(theme?.kittyGraphics);
	const light = theme?.light === undefined ? /(?:^|;)(?:7|15)$/.test(process.env.COLORFGBG ?? "") : Boolean(theme.light);
	const cols = typeof theme?.columns === "number" ? Math.max(0, Math.min(65535, theme.columns | 0)) : 80;
	const codeColor = light ? `${esc}[48;5;254m${esc}[38;5;124m` : `${esc}[48;5;236m${esc}[38;5;215m`;
	const style = (text: string, start: number, end = 0): string => colors ? `${esc}[${start}m${text}${esc}[${end}m` : text;
	const hyperlink = (text: string, href: string): string => links && href ? `${esc}]8;;${href.replace(controls, "")}${esc}\\${text}${esc}]8;;${esc}\\` : text;
	return parseMarkdown<string>(input, { flags: ansiFlags, ids: false, autolinkHeadings: false, tagFilter: false }, {
		text(item, kind, text) {
			if (kind === SOFT_BR) item.parts.push(" ");
			else if (kind === RAW) item.parts.push(style(text.replace(controls, ""), 2, 22));
			else item.parts.push(text.replace(controls, ""));
		},
		leave(item, parent, list) {
			let text = item.parts.join("");
			if (item.insideImage) { parent.parts.push(text); return; }
			switch (item.tag) {
				case EM: parent.parts.push(style(text, 3, 23)); return;
				case STRONG: parent.parts.push(style(text, 1, 22)); return;
				case DEL: parent.parts.push(style(text, 9, 29)); return;
				case U: parent.parts.push(style(text, 4, 24)); return;
				case CODE_SPAN: parent.parts.push(colors ? `${codeColor}${text}${esc}[39m${esc}[49m` : text); return;
				case A: {
					const href = hrefAttribute(item, false).replace(controls, "");
					const label = style(style(text, 4, 24), 34, 39);
					if (links || !href) parent.parts.push(hyperlink(label, href));
					else parent.parts.push(label + (colors ? `${esc}[2m (${href}${esc}[2m)${esc}[39m${esc}[22m` : ` (${href})`));
					return;
				}
				case IMG: {
					const src = item.attr.decoded.replace(controls, "");
					const image = kitty && parent.tag !== TH && parent.tag !== TD && parent.tag !== HEADING ? kittyImage(src) : undefined;
					const alt = text || item.title.decoded.replace(controls, "") || "(image)";
					parent.parts.push(image ?? hyperlink(style(colors ? `📷 ${alt}` : `[img] ${alt}`, 35), src.startsWith("data:") || parent.tag === A ? "" : src));
					return;
				}
				case WIKI: case MATH: case MATH_DISPLAY: parent.parts.push(text); return;
				case HR: addLine(parent, style((colors ? "─" : "-").repeat(cols ? Math.min(60, cols) : 60), 2) + "\n", true); return;
				case HTML: addLine(parent, text, true); return;
				case HEADING: {
					const width = Math.max(3, stringWidth(text));
					const color = [35, 36, 33, 32, 34, 37][item.arg - 1];
					text = (colors ? `${esc}[1m${esc}[${color}m${text}${reset}` : text) + "\n";
					if (item.arg < 3) text += style((item.arg === 1 ? colors ? "═" : "=" : colors ? "─" : "-").repeat(width), 2) + "\n";
					addLine(parent, text, true);
					return;
				}
				case P:
					if (cols > 0 && stringWidth(text) > cols) text = wrapAnsi(text, cols, { hard: true });
					addLine(parent, text + (colors ? reset : "") + "\n", true);
					return;
				case LI: {
					const ordered = list?.tag === OL;
					const indent = " ".repeat(2 + (ordered ? 1 : 0));
					const marker = item.arg ? item.arg === 2 ? colors ? "☒ " : "[x] " : colors ? "☐ " : "[ ] " : ordered ? `${list.start + item.index}. ` : colors ? "• " : "* ";
					const markerColor = item.arg ? item.arg === 2 ? 32 : 2 : 36;
					const lines = text.replace(/\n$/, "").split("\n");
					const nextIndent = " ".repeat(indent.length + stringWidth(marker));
					parent.parts.push(indent + style(marker, markerColor) + lines[0]);
					for (let i = 1; i < lines.length; i++) parent.parts.push("\n" + (lines[i] ? nextIndent + lines[i] : ""));
					parent.parts.push("\n");
					return;
				}
				case UL: case OL: addLine(parent, text, false); return;
				case QUOTE: {
					const bar = colors ? "│" : "|";
					const lines = text.replace(/\n$/, "").split("\n");
					const color = light ? 246 : 242;
					const prefix = (s: string): string => colors ? `${esc}[38;5;${color}m${s}${esc}[39m` : s;
					addLine(parent, lines.map(line => line ? prefix(`${bar} `) + line : prefix(bar)).join("\n") + "\n", true);
					return;
				}
				case CODE: {
					const language = item.attr.raw;
					const safe = language.replace(controls, "");
					const top = colors
						? `${safe ? style("┌─ ", 2) : `${esc}[2m${style("┌─", 2)}`}${safe ? `${esc}[2m${style(safe, 3)}` : ""}`
						: "+-" + (safe ? ` ${safe}` : "");
					const bar = style(colors ? "│ " : "| ", 2);
					const syntax: typeof Syntax | undefined = colors && /^(?:[cm]?[jt]s|[jt]sx|javascript|typescript)$/i.test(safe)
						? builtin("internal:bun/print-error")
						: undefined;
					const lines = text === "" ? "" : text.replace(/\n$/, "").split("\n")
						.map(line => bar + (syntax === undefined ? line : syntax.highlightJavaScript(line, true)) + "\n").join("");
					addLine(parent, `${top}\n${lines}${style(colors ? "└─" : "+-", 2)}\n`, true);
					return;
				}
				case TH: case TD: (parent.cells ??= []).push({ text, align: alignment[item.arg] }); return;
				case TR: (parent.rows ??= []).push(item.cells ?? []); return;
				case THEAD: case TBODY:
					if (item.rows !== undefined) for (const row of item.rows) (parent.rows ??= []).push(row);
					return;
				case TABLE: addLine(parent, terminalTable(item.rows ?? [], colors, cols), true); return;
				default: parent.parts.push(text);
			}
		},
	}).join("");
}

setLength(html, 1);
export const markdown = { html, ansi, render, react };
