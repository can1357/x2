// Terminal display operations from Bun 1.4.4's stringWidth.cpp, stripANSI.cpp and wrapAnsi.cpp.
import * as icu from "internal:icu";
import { SafeMapOf } from "internal:primordials";

function text(value: unknown): string {
	if (typeof value === "symbol") throw new TypeError("Cannot convert a symbol to a string");
	return typeof value === "string" ? value : String(value);
}

/** Bun's option reader accepts inherited options, but not properties added to Object.prototype. */
function option(options: object, key: string, fallback: boolean): boolean {
	for (let owner: object | null = options; owner !== null && owner !== Object.prototype; owner = Object.getPrototypeOf(owner)) {
		if (!Object.prototype.hasOwnProperty.call(owner, key)) continue;
		const value = (options as Record<string, unknown>)[key];
		return value == null || value === "" ? fallback : Boolean(value);
	}
	return fallback;
}

export function stringWidth(input?: unknown, options?: unknown): number {
	if (input === undefined) return 0;
	const str = text(input);
	if (str === "") return 0;
	if (options == null || (typeof options !== "object" && typeof options !== "function")) {
		return icu.displayWidth(str, false, false, false);
	}
	const direct = icu.tryDisplayWidth(str, options);
	if (direct !== undefined) return direct;
	const countAnsi = option(options, "countAnsiEscapeCodes", false);
	const wide = !option(options, "ambiguousIsNarrow", true);
	return icu.displayWidth(str, countAnsi, wide, option(options, "perCodePoint", false));
}

export function stripANSI(input?: unknown): string {
	return icu.stripANSI(text(input));
}

export interface WrapAnsiOptions {
	hard?: boolean;
	wordWrap?: boolean;
	trim?: boolean;
	ambiguousIsNarrow?: boolean;
}

const escapeIntroducer = /[\x1b\x90\x98\x9b\x9d-\x9f]/;
const sgrCloses = SafeMapOf<number, number>([
	[1, 22], [2, 22], [3, 23], [20, 23], [4, 24], [21, 24], [5, 25], [6, 25],
	[7, 27], [8, 28], [9, 29], [51, 54], [52, 54], [53, 55], [58, 59], [73, 75], [74, 75],
]);

function sgrClose(code: number): number {
	if ((code >= 30 && code <= 38) || (code >= 90 && code <= 97)) return 39;
	if ((code >= 40 && code <= 48) || (code >= 100 && code <= 107)) return 49;
	return sgrCloses.get(code) ?? 0;
}

function introducesEscape(c: number): boolean {
	return c === 0x1b || c === 0x90 || c === 0x98 || c === 0x9b || (c >= 0x9d && c <= 0x9f);
}

interface AnsiState {
	sgr: number;
	link: string;
}

function trackSgr(value: string, body: number, end: number, state: AnsiState): void {
	let code = 0;
	for (let i = body; i < end; i++) {
		const digit = value.charCodeAt(i) - 0x30;
		if (digit < 0 || digit > 9) return;
		code = (code * 10 + digit) >>> 0;
	}
	state.sgr = code === 39 ? 0 : code;
}

function trackHyperlink(value: string, body: number, end: number, state: AnsiState): void {
	if (end < body + 3 || value[body] !== "8" || value[body + 1] !== ";") return;
	const separator = value.indexOf(";", body + 2);
	if (separator < 0 || separator >= end) return;
	state.link = separator + 1 === end ? "" : value.slice(body + 2, end);
}

/** Consume one ECMA-48 sequence. A new ESC aborts an unfinished sequence;
 * OSC 8 only updates the link state if terminated by BEL or ST. */
function scanEscape(value: string, start: number, limit: number, state?: AnsiState): number {
	let body = start + 1;
	let kind = value.charCodeAt(start);
	if (kind === 0x1b) {
		if (body === limit) return body;
		const next = value.charCodeAt(body);
		switch (next) {
			case 0x5b: kind = 0x9b; break; // CSI
			case 0x5d: kind = 0x9d; break; // OSC
			case 0x50: case 0x58: case 0x5e: case 0x5f: kind = 0x90; break; // control strings
			default:
				if (next >= 0x20 && next <= 0x2f) {
					const final = body + 1;
					return final < limit && value.charCodeAt(final) !== 0x1b ? final + 1 : final;
				}
				// Fe/Fs, three abort characters, or a malformed continuation.
				return (next >= 0x30 && next <= 0x7e) || next === 0x18 || next === 0x1a || next === 0x9c ? body + 1 : body;
		}
		body++;
	}

	if (kind === 0x9b) {
		for (let i = body; i < limit; i++) {
			const c = value.charCodeAt(i);
			if (c === 0x1b) return i;
			if (c >= 0x40 && c <= 0x7e) {
				if (c === 0x6d && state !== undefined) trackSgr(value, body, i, state);
				return i + 1;
			}
			if (c === 0x18 || c === 0x1a || c === 0x9c) return i + 1;
		}
	} else {
		const osc = kind === 0x9d;
		for (let i = body; i < limit; i++) {
			const c = value.charCodeAt(i);
			if (c === 0x1b) {
				if (i + 1 >= limit || value[i + 1] !== "\\") return i;
				if (osc && state !== undefined) trackHyperlink(value, body, i, state);
				return i + 2;
			}
			if ((osc && c === 7) || c === 0x9c) {
				if (osc && state !== undefined) trackHyperlink(value, body, i, state);
				return i + 1;
			}
			if (c === 0x18 || c === 0x1a) return i + 1;
		}
	}
	return limit;
}

function skipEscapes(value: string, start: number): number {
	while (introducesEscape(value.charCodeAt(start))) start = scanEscape(value, start, value.length);
	return start;
}

function wordEnd(value: string, start: number, hasEscapes: boolean): number {
	let space = value.indexOf(" ", start);
	if (space === -1) return value.length;
	if (!hasEscapes) return space;
	for (let i = start; i < space;) {
		if (!introducesEscape(value.charCodeAt(i))) {
			i++;
			continue;
		}
		i = scanEscape(value, i, value.length);
		if (i > space) {
			space = value.indexOf(" ", i);
			if (space === -1) return value.length;
		}
	}
	return space;
}

function width(value: string, wide: boolean): number {
	return value === "" ? 0 : icu.displayWidth(value, false, wide, false);
}

class WrapRow {
	parts: string[] = [];
	// Leading trim can encounter an arbitrarily long run of zero-width styles.
	// Resume at the previous stop instead of rescanning that run for every word.
	private trimAt = 0;
	private leadingTrimmed = false;

	append(value: string): void {
		if (value !== "") this.parts.push(value);
	}

	text(): string {
		return this.parts.length <= 1 ? this.parts[0] ?? "" : this.parts.join("");
	}

	trimLeading(): number {
		if (this.leadingTrimmed) return 0;
		let removed = 0;
		for (; this.trimAt < this.parts.length; this.trimAt++) {
			const chunk = this.parts[this.trimAt];
			let start = 0;
			let kept = "";
			for (let i = 0; i < chunk.length;) {
				const c = chunk.charCodeAt(i);
				if (introducesEscape(c)) {
					i = scanEscape(chunk, i, chunk.length);
				} else if (c === 32 || c === 9) {
					kept += chunk.slice(start, i);
					start = ++i;
					if (c === 32) removed++;
				} else {
					this.leadingTrimmed = true;
					break;
				}
			}
			if (start !== 0) this.parts[this.trimAt] = kept + chunk.slice(start);
			if (this.leadingTrimmed) break;
		}
		while (this.parts.length !== 0 && this.parts[this.parts.length - 1] === "") this.parts.pop();
		this.trimAt = Math.min(this.trimAt, this.parts.length);
		return removed;
	}
}

function trimTrailing(row: string, wide: boolean): string {
	if (!row.includes(" ")) return row;
	if (/^[\x20-\x7e]*$/.test(row)) return row.replace(/ +$/, "");
	const hasEscapes = escapeIntroducer.test(row);
	let lastVisibleEnd = 0;
	for (let start = 0; start < row.length;) {
		const end = wordEnd(row, start, hasEscapes);
		if (width(row.slice(start, end), wide) !== 0) lastVisibleEnd = end;
		start = end + 1;
	}
	if (lastVisibleEnd === row.length) return row;
	// Past the last word with width, remove separator spaces, but keep zero-width
	// characters (including tabs, ZWJ and combining marks) and whole escapes.
	let segment = lastVisibleEnd;
	const kept = [row.slice(0, segment)];
	for (let i = segment; i < row.length;) {
		if (introducesEscape(row.charCodeAt(i))) {
			i = scanEscape(row, i, row.length);
		} else if (row[i] === " ") {
			if (segment < i) kept.push(row.slice(segment, i));
			segment = ++i;
		} else {
			i++;
		}
	}
	kept.push(row.slice(segment));
	return kept.join("");
}

function wrapWord(rows: WrapRow[], word: string, columns: number, wide: boolean): void {
	let row = rows[rows.length - 1];
	let visible = width(row.text(), wide);
	let segment = 0;
	for (let i = 0; i < word.length;) {
		if (introducesEscape(word.charCodeAt(i))) {
			i = scanEscape(word, i, word.length);
			continue;
		}
		const cp = word.codePointAt(i)!;
		const scalar = cp < 0xa0 ? (cp >= 0x20 && cp < 0x7f ? 1 : 0) : icu.scalarWidth(cp, wide);
		if (visible + scalar > columns) {
			row.append(word.slice(segment, i));
			row = new WrapRow();
			rows.push(row);
			segment = i;
			visible = 0;
		}
		visible += scalar;
		i += cp > 0xffff ? 2 : 1;
		if (visible === columns && i < word.length) {
			row.append(word.slice(segment, i));
			row = new WrapRow();
			rows.push(row);
			segment = i;
			visible = 0;
		}
	}
	row.append(word.slice(segment));
	if (visible === 0 && row.parts.length !== 0 && rows.length > 1) {
		// An escape-only tail belongs to the previous row.
		rows.pop();
		rows[rows.length - 1].append(row.text());
	}
}

function joinRows(rows: WrapRow[], trim: boolean, wide: boolean, hasEscapes: boolean): string {
	if (rows.length === 1) {
		const row = rows[0].text();
		return trim ? trimTrailing(row, wide) : row;
	}
	const output: string[] = [];
	const state: AnsiState = { sgr: 0, link: "" };
	let close = 0;
	for (let index = 0; index < rows.length; index++) {
		let row = rows[index].text();
		if (trim) row = trimTrailing(row, wide);
		if (index > 0) {
			output.push("\n");
			if (close !== 0) output.push(`\x1b[${state.sgr}m`);
			if (state.link !== "") output.push(`\x1b]8;${state.link}\x07`);
		}
		output.push(row);
		if (!hasEscapes || index + 1 === rows.length) continue;
		for (let i = 0; i < row.length;) {
			if (introducesEscape(row.charCodeAt(i))) i = scanEscape(row, i, row.length, state);
			else i++;
		}
		close = sgrClose(state.sgr);
		if (state.link !== "") output.push("\x1b]8;;\x07");
		if (close !== 0) output.push(`\x1b[${close}m`);
	}
	return output.join("");
}

function wrapLine(line: string, columns: number, hard: boolean, wordWrap: boolean, trim: boolean, wide: boolean): string {
	if (line === "" || (trim && /^[ \t]*$/.test(line))) return "";
	const hasEscapes = escapeIntroducer.test(line);
	const rows = [new WrapRow()];
	// Negative cached width means a hard wrap or a grapheme crossing a word seam
	// made simple column addition inaccurate.
	let cachedWidth = 0;
	for (let start = 0;;) {
		const end = wordEnd(line, start, hasEscapes);
		const word = line.slice(start, end);
		let row = rows[rows.length - 1];
		const removed = trim ? row.trimLeading() : 0;
		let rowWidth = cachedWidth < 0 ? width(row.text(), wide) : Math.max(0, cachedWidth - removed);
		let hasSeparator = true;
		let rowTail = 32;

		if (start !== 0) {
			if (rowWidth >= columns && (!wordWrap || !trim)) {
				row = new WrapRow();
				rows.push(row);
				rowWidth = 0;
			}
			if (rowWidth > 0 || !trim) {
				row.append(" ");
				rowWidth++;
			} else if (row.parts.length !== 0) {
				hasSeparator = false;
				const tail = row.parts[row.parts.length - 1];
				rowTail = tail.charCodeAt(tail.length - 1);
			}
		}

		const wordWidth = width(word, wide);
		let split = false;
		if (hard && wordWidth > columns) {
			const available = Math.max(0, columns - rowWidth);
			const breaksHere = 1 + Math.floor((wordWidth - available - 1) / columns);
			const breaksNext = Math.floor((wordWidth - 1) / columns);
			if (breaksNext < breaksHere) rows.push(new WrapRow());
			split = true;
		} else {
			if (rowWidth + wordWidth > columns && rowWidth > 0 && wordWidth > 0) {
				if (!wordWrap && rowWidth < columns) {
					split = true;
				} else {
					row = new WrapRow();
					rows.push(row);
					rowWidth = 0;
				}
			}
			split ||= rowWidth + wordWidth > columns && !wordWrap;
		}
		if (split) {
			wrapWord(rows, word, columns, wide);
			cachedWidth = -1;
		} else {
			row.append(word);
			const first = word.codePointAt(hasEscapes ? skipEscapes(word, 0) : 0);
			const additive = first === undefined || (hasSeparator
				? first < 0x80 || !icu.joinsSpace(first)
				: rowTail < 0x80 && first < 0x80);
			cachedWidth = additive ? rowWidth + wordWidth : -1;
		}
		if (end === line.length) break;
		start = end + 1;
	}
	return joinRows(rows, trim, wide, hasEscapes);
}

/** Wrap a terminal string without splitting ANSI escapes, and reopen styles and OSC 8 links. */
export function wrapAnsi(input?: unknown, columns?: number, options?: WrapAnsiOptions): string {
	const value = text(input);
	if (value === "") return value;
	const count = columns === undefined ? 0 : Math.trunc(+columns);
	const limit = count > 0 && Number.isFinite(count) ? count : 0;
	let hard = false;
	let wordWrap = true;
	let trim = true;
	let wide = false;
	if (options != null && (typeof options === "object" || typeof options === "function")) {
		hard = Boolean(options.hard);
		wordWrap = options.wordWrap !== false;
		trim = options.trim !== false;
		const narrow = options.ambiguousIsNarrow;
		wide = narrow !== undefined && !narrow;
	}
	if (limit === 0) return value;
	const lines = value.split(/\r\n|\r|\n/);
	for (let i = 0; i < lines.length; i++) lines[i] = wrapLine(lines[i], limit, hard, wordWrap, trim, wide);
	return lines.join("\n");
}
