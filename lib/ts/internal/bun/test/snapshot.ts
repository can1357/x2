// internal:bun/test/snapshot — snapshot storage for `toMatchSnapshot`, `toMatchInlineSnapshot`
// and the `toThrowErrorMatching*Snapshot` matchers: the `__snapshots__/<file>.snap` files, the
// rewrites of inline-snapshot call sites in test files, and the run-wide snapshot counts.
//
// Ported from Bun's test_runner/snapshot.rs (`Snapshots`) and the snapshot half of
// test_runner/expect.rs (`get_snapshot_name`, `snapshot`, `inline_snapshot`,
// `trim_leading_whitespace_for_inline_snapshot`). The matchers themselves (argument checks,
// property matchers, the diff message) live in expect.ts; this module returns data and throws
// only the errors Bun throws from the storage layer.

import { Buffer } from "node:buffer";
import fs from "node:fs";
import { highlightJavaScript, parseStack } from "internal:bun/print-error";
import { printDiff } from "internal:bun/test/diff";
import { inspect } from "internal:bun/inspect";
import { prettyFmt } from "internal:bun/pretty-fmt";
import { prettyFormat } from "internal:bun/test/format";
import type { RunningTest } from "internal:bun/test/state";
import { state } from "internal:bun/test/state";

/** The outcome of comparing a value with its stored snapshot. */
export interface SnapshotMatch {
    /** Whether the value matched, or a new snapshot was recorded. */
    pass: boolean;
    /** The stored snapshot when it did not match (inline: with its indentation trimmed). */
    expected: string | undefined;
    /** The value serialized the way snapshots store it. */
    actual: string;
    /** A matcher error for the caller to throw after the matcher signature (rendered with
     * `state.colors`; starts with `"\n\n"`). Only `matchInlineSnapshot` sets it. */
    matcherError?: string;
}

/** The run-wide snapshot numbers of the summary (`Snapshots.total/passed/failed/added`). */
export interface SnapshotCounts {
    total: number;
    passed: number;
    failed: number;
    added: number;
}

/** A recorded rewrite of an inline-snapshot call site (`InlineSnapshotToWrite`). */
interface InlineSnapshotToWrite {
    /** Line of the call expression in the test file, 1-based (as `Error().stack` reports it). */
    line: number;
    /** Column of the call expression, 1-based, in code points. */
    col: number;
    value: string;
    hasMatchers: boolean;
    isAdded: boolean;
    kind: string;
    startIndent: string | undefined;
    endIndent: string | undefined;
}

/** The open `.snap` file of the test file whose snapshots are being matched. */
interface CurrentFile {
    /** Absolute path of the test file. */
    testFile: string;
    /** Path of its `.snap` file. */
    path: string;
    fd: number;
}

const FILE_HEADER = "// Bun Snapshot v1, https://bun.sh/docs/test/snapshots\n";
const SNAPSHOTS_DIR_NAME = "__snapshots__/";

const snapshots = {
    total: 0,
    added: 0,
    passed: 0,
    failed: 0,
    /** Contents the current `.snap` file will be written with, as UTF-8 chunks. */
    fileBuf: [] as Buffer[],
    /** Snapshot values by `"<name> <counter>"`. */
    values: new Map<string, string>(),
    /** `toMatchSnapshot` calls per snapshot name. */
    counts: new Map<string, number>(),
    current: undefined as CurrentFile | undefined,
    /** Directory whose `__snapshots__/` was last created or found. */
    snapshotDirPath: undefined as string | undefined,
    /** Inline-snapshot rewrites by test file, in the order files first recorded one. */
    inlineSnapshotsToWrite: new Map<string, InlineSnapshotToWrite[]>(),
};

/** Thrown by the storage layer; `matchSnapshot` turns it into Bun's message. */
class SnapshotError {
    constructor(readonly kind: "mkdir" | "open" | "write" | "other") {}
}

// ── serialization and escaping ──────────────────────────────────────────────────────────────────

/** Replaces lone surrogates with U+FFFD, as Bun's UTF-8 conversion of JS strings does. */
function wellFormed(text: string): string {
    let out = "";
    let start = 0;
    for (let i = 0; i < text.length; i++) {
        const c = text.charCodeAt(i);
        if (c < 0xd800 || c > 0xdfff) continue;
        if (c <= 0xdbff && i + 1 < text.length) {
            const d = text.charCodeAt(i + 1);
            if (d >= 0xdc00 && d <= 0xdfff) {
                i++;
                continue;
            }
        }
        out += `${text.slice(start, i)}\ufffd`;
        start = i + 1;
    }
    return start === 0 ? text : out + text.slice(start);
}

/**
 * Serializes a value the way snapshots store it (`jest_snapshot_pretty_format`:
 * `JestPrettyFormat` without colors, strings quoted).
 */
export function serialize(value: unknown): string {
    return wellFormed(prettyFormat(value, { colors: false, quoteStrings: true }));
}

function hex(c: number, width: number): string {
    return c.toString(16).toUpperCase().padStart(width, "0");
}

/** The body of a backtick-quoted JS string (`write_pre_quoted_string` with quote `` ` ``). */
function escapeBacktick(text: string): string {
    let out = "";
    let start = 0;
    for (let i = 0; i < text.length; ) {
        const c = text.codePointAt(i) as number;
        const width = c > 0xffff ? 2 : 1;
        let escaped: string | undefined;
        if (c >= 0x20 && c <= 0x7e) {
            if (c === 0x5c) escaped = "\\\\";
            else if (c === 0x60) escaped = "\\`";
            else if (c === 0x24 && text.charCodeAt(i + 1) === 0x7b) escaped = "\\$";
        } else if (c > 0x7e) {
            if (c === 0xfeff || c === 0x2028 || c === 0x2029 || (c >= 0xd800 && c <= 0xdfff)) {
                escaped = `\\u${hex(c, 4)}`;
            }
        } else if (c !== 0x0a && c !== 0x09) {
            switch (c) {
                case 0x07:
                    escaped = "\\x07";
                    break;
                case 0x08:
                    escaped = "\\b";
                    break;
                case 0x0c:
                    escaped = "\\f";
                    break;
                case 0x0d:
                    escaped = "\\r";
                    break;
                case 0x0b:
                    escaped = "\\v";
                    break;
                default:
                    escaped = `\\x${hex(c, 2)}`;
            }
        }
        if (escaped !== undefined) {
            out += text.slice(start, i) + escaped;
            start = i + width;
        }
        i += width;
    }
    return start === 0 ? text : out + text.slice(start);
}

// ── JS scanning (the `.snap` reader and inline call sites) ──────────────────────────────────────

const Tok = {
    Eof: 0,
    Ident: 1,
    Str: 2,
    Template: 3,
    Number: 4,
    Regex: 5,
    Punct: 6,
    PrivateName: 7,
} as const;
type Tok = (typeof Tok)[keyof typeof Tok];

interface Token {
    kind: Tok;
    start: number;
    end: number;
    /** Punctuator text, identifier source text. */
    text: string;
    /** Template literal with `${…}` parts. */
    substitutions?: boolean;
    /** A line terminator precedes the token. */
    newlineBefore: boolean;
}

const PUNCTUATORS = [
    ">>>=",
    "...",
    "===",
    "!==",
    "**=",
    "<<=",
    ">>=",
    ">>>",
    "&&=",
    "||=",
    "??=",
    "=>",
    "==",
    "!=",
    "<=",
    ">=",
    "&&",
    "||",
    "??",
    "?.",
    "++",
    "--",
    "+=",
    "-=",
    "*=",
    "/=",
    "%=",
    "&=",
    "|=",
    "^=",
    "**",
    "<<",
    ">>",
];

const REGEX_AFTER_KEYWORD: Record<string, true> = {
    return: true,
    typeof: true,
    instanceof: true,
    in: true,
    of: true,
    new: true,
    delete: true,
    void: true,
    throw: true,
    case: true,
    do: true,
    else: true,
    yield: true,
    await: true,
};

const NUMBER = /(?:0[xXoObB][0-9a-fA-F_]+n?|(?:\d[\d_]*\.?[\d_]*|\.\d[\d_]*)(?:[eE][+-]?\d+)?n?)/y;

function isLineTerminator(c: number): boolean {
    return c === 0x0a || c === 0x0d || c === 0x2028 || c === 0x2029;
}

function isWhitespace(c: number): boolean {
    return (
        c === 0x20 ||
        c === 0x09 ||
        c === 0x0b ||
        c === 0x0c ||
        c === 0xa0 ||
        c === 0xfeff ||
        c === 0x1680 ||
        (c >= 0x2000 && c <= 0x200a) ||
        c === 0x202f ||
        c === 0x205f ||
        c === 0x3000
    );
}

function isIdentChar(c: number): boolean {
    return (
        (c >= 0x61 && c <= 0x7a) ||
        (c >= 0x41 && c <= 0x5a) ||
        (c >= 0x30 && c <= 0x39) ||
        c === 0x24 ||
        c === 0x5f ||
        c === 0x5c ||
        (c >= 0x80 && !isWhitespace(c) && !isLineTerminator(c))
    );
}

/** A forgiving JS tokenizer: enough to find statements, arguments and call chains. */
class Scanner {
    /** The previous significant token, which decides between `/` and a regex literal. */
    private prev: Token | undefined;

    constructor(readonly text: string) {}

    /** Index of the first character at or after `i` that is not whitespace or a comment. */
    skipTrivia(i: number): number {
        const text = this.text;
        while (i < text.length) {
            const c = text.charCodeAt(i);
            if (isWhitespace(c) || isLineTerminator(c)) {
                i++;
            } else if (c === 0x2f && text.charCodeAt(i + 1) === 0x2f) {
                i += 2;
                while (i < text.length && !isLineTerminator(text.charCodeAt(i))) i++;
            } else if (c === 0x2f && text.charCodeAt(i + 1) === 0x2a) {
                const end = text.indexOf("*/", i + 2);
                i = end < 0 ? text.length : end + 2;
            } else {
                break;
            }
        }
        return i;
    }

    /** Reads the token after the trivia at `i`. */
    next(i: number): Token {
        const text = this.text;
        const start = this.skipTrivia(i);
        let newlineBefore = false;
        for (let k = i; k < start; k++) {
            if (isLineTerminator(text.charCodeAt(k))) {
                newlineBefore = true;
                break;
            }
        }
        const token = this.read(start, newlineBefore);
        this.prev = token;
        return token;
    }

    /** Forgets the previous token (the next `/` starts a regex). */
    reset(prev?: Token): void {
        this.prev = prev;
    }

    private read(start: number, newlineBefore: boolean): Token {
        const text = this.text;
        if (start >= text.length) return { kind: Tok.Eof, start, end: start, text: "", newlineBefore };
        const c = text.charCodeAt(start);
        if (c === 0x22 || c === 0x27) {
            let j = start + 1;
            while (j < text.length) {
                const d = text.charCodeAt(j);
                if (d === c) {
                    j++;
                    break;
                }
                if (d === 0x5c) j++;
                else if (d === 0x0a || d === 0x0d) break;
                j++;
            }
            return { kind: Tok.Str, start, end: Math.min(j, text.length), text: "", newlineBefore };
        }
        if (c === 0x60) {
            const [end, substitutions] = this.template(start);
            return { kind: Tok.Template, start, end, text: "", substitutions, newlineBefore };
        }
        if (c === 0x23 && start + 1 < text.length && isIdentChar(text.charCodeAt(start + 1))) {
            const end = this.identEnd(start + 1);
            return { kind: Tok.PrivateName, start, end, text: text.slice(start, end), newlineBefore };
        }
        if ((c >= 0x30 && c <= 0x39) || (c === 0x2e && isDigit(text.charCodeAt(start + 1)))) {
            NUMBER.lastIndex = start;
            const m = NUMBER.exec(text);
            const end = m ? start + m[0].length : start + 1;
            return { kind: Tok.Number, start, end, text: text.slice(start, end), newlineBefore };
        }
        if (isIdentChar(c)) {
            const end = this.identEnd(start);
            return { kind: Tok.Ident, start, end, text: text.slice(start, end), newlineBefore };
        }
        if (c === 0x2f && this.regexAllowed()) {
            let j = start + 1;
            let inClass = false;
            while (j < text.length) {
                const d = text.charCodeAt(j);
                if (isLineTerminator(d)) break;
                if (d === 0x5c) j++;
                else if (d === 0x5b) inClass = true;
                else if (d === 0x5d) inClass = false;
                else if (d === 0x2f && !inClass) {
                    j++;
                    break;
                }
                j++;
            }
            while (j < text.length && isIdentChar(text.charCodeAt(j))) j++;
            return { kind: Tok.Regex, start, end: j, text: "", newlineBefore };
        }
        for (const p of PUNCTUATORS) {
            if (text.startsWith(p, start)) {
                if (p === "?." && isDigit(text.charCodeAt(start + 2))) continue;
                return { kind: Tok.Punct, start, end: start + p.length, text: p, newlineBefore };
            }
        }
        const width = c >= 0xd800 && c <= 0xdbff ? 2 : 1;
        return { kind: Tok.Punct, start, end: start + width, text: text.slice(start, start + width), newlineBefore };
    }

    private identEnd(i: number): number {
        const text = this.text;
        while (i < text.length) {
            const c = text.charCodeAt(i);
            if (c === 0x5c && text.charCodeAt(i + 1) === 0x75) {
                if (text.charCodeAt(i + 2) === 0x7b) {
                    const close = text.indexOf("}", i + 3);
                    i = close < 0 ? text.length : close + 1;
                } else {
                    i += 6;
                }
            } else if (c !== 0x5c && isIdentChar(c)) {
                i++;
            } else {
                break;
            }
        }
        return Math.min(i, text.length);
    }

    private regexAllowed(): boolean {
        const prev = this.prev;
        if (prev === undefined) return true;
        switch (prev.kind) {
            case Tok.Ident:
                return Object.hasOwn(REGEX_AFTER_KEYWORD, prev.text);
            case Tok.Punct:
                return prev.text !== ")" && prev.text !== "]" && prev.text !== "}";
            default:
                return false;
        }
    }

    /** End of the template literal at `start` and whether it has substitutions. */
    private template(start: number): [number, boolean] {
        const text = this.text;
        let substitutions = false;
        let j = start + 1;
        while (j < text.length) {
            const d = text.charCodeAt(j);
            if (d === 0x5c) {
                j += 2;
            } else if (d === 0x60) {
                return [j + 1, substitutions];
            } else if (d === 0x24 && text.charCodeAt(j + 1) === 0x7b) {
                substitutions = true;
                const saved = this.prev;
                this.prev = undefined;
                j = this.skipGroup(j + 1);
                this.prev = saved;
            } else {
                j++;
            }
        }
        return [text.length, substitutions];
    }

    /** Given the index of an opening bracket, the index after its matching closing bracket. */
    skipGroup(open: number): number {
        this.prev = { kind: Tok.Punct, start: open, end: open + 1, text: this.text[open], newlineBefore: false };
        let depth = 1;
        let i = open + 1;
        for (;;) {
            const token = this.next(i);
            if (token.kind === Tok.Eof) return token.end;
            i = token.end;
            if (token.kind !== Tok.Punct) continue;
            if (token.text === "(" || token.text === "[" || token.text === "{") depth++;
            else if (token.text === ")" || token.text === "]" || token.text === "}") {
                depth--;
                if (depth === 0) return i;
            }
        }
    }

    /** Skips an assignment expression starting with `token`; returns the token after it (the
     * `lexer.loc()` once Bun's `parse_expr(Level::Comma)` returns). */
    skipExpression(token: Token): Token {
        let t = token;
        for (;;) {
            if (t.kind === Tok.Eof) return t;
            if (t.kind === Tok.Punct) {
                if (t.text === "," || t.text === ")" || t.text === "]" || t.text === "}" || t.text === ";") return t;
                if (t.text === "(" || t.text === "[" || t.text === "{") {
                    t = this.next(this.skipGroup(t.start));
                    continue;
                }
            }
            t = this.next(t.end);
        }
    }
}

function isDigit(c: number): boolean {
    return c >= 0x30 && c <= 0x39;
}

/** Whether the expression `first … (before end)` is a string literal (Bun's `EString`). */
function stringLiteralAt(scanner: Scanner, first: Token, end: Token): boolean {
    if (first.kind === Tok.Str || (first.kind === Tok.Template && !first.substitutions)) {
        return scanner.skipTrivia(first.end) === end.start;
    }
    if (first.kind === Tok.Punct && first.text === "(") {
        const close = scanner.skipGroup(first.start);
        if (scanner.skipTrivia(close) !== end.start) return false;
        scanner.reset(first);
        const inner = scanner.next(first.end);
        const after = scanner.skipExpression(inner);
        return after.text === ")" && after.end === close && stringLiteralAt(scanner, inner, after);
    }
    return false;
}

/** The value of a string literal token's source text (`EString.slice`). Unescaped runs are
 * copied as slices: x2 does not join two lone surrogate halves into one character. */
function cookString(source: string): string {
    const quote = source[0];
    const template = quote === "`";
    let body = source.slice(1, source.length > 1 && source[source.length - 1] === quote ? -1 : undefined);
    if (template) body = body.replace(/\r\n?/g, "\n");
    let out = "";
    let run = 0;
    for (let i = body.indexOf("\\"); i >= 0 && i < body.length; i = body.indexOf("\\", i)) {
        out += body.slice(run, i);
        const e = body[i + 1];
        i += 2;
        switch (e) {
            case "n":
                out += "\n";
                break;
            case "t":
                out += "\t";
                break;
            case "r":
                out += "\r";
                break;
            case "b":
                out += "\b";
                break;
            case "f":
                out += "\f";
                break;
            case "v":
                out += "\v";
                break;
            case "\r":
                if (body[i] === "\n") i++;
                break;
            case "\n":
            case "\u2028":
            case "\u2029":
                break;
            case "x":
                out += String.fromCharCode(Number.parseInt(body.slice(i, i + 2), 16));
                i += 2;
                break;
            case "u": {
                let code: number;
                if (body[i] === "{") {
                    const close = body.indexOf("}", i + 1);
                    code = Number.parseInt(body.slice(i + 1, close), 16);
                    i = close + 1;
                } else {
                    code = Number.parseInt(body.slice(i, i + 4), 16);
                    i += 4;
                    const low = /^\\u([dD][c-fC-F][0-9a-fA-F]{2})/.exec(body.slice(i, i + 6));
                    if (code >= 0xd800 && code <= 0xdbff && low !== null) {
                        code = 0x10000 + ((code - 0xd800) << 10) + (Number.parseInt(low[1], 16) - 0xdc00);
                        i += 6;
                    }
                }
                out += String.fromCodePoint(code);
                break;
            }
            default:
                if (e >= "0" && e <= "7" && !template) {
                    let digits = e;
                    while (digits.length < 3 && body[i] >= "0" && body[i] <= "7") {
                        const more = digits + body[i];
                        if (Number.parseInt(more, 8) > 255) break;
                        digits = more;
                        i++;
                    }
                    out += String.fromCharCode(Number.parseInt(digits, 8));
                } else if (e === "0") {
                    out += "\0";
                } else if (e !== undefined) {
                    // `\` + a surrogate pair keeps both halves.
                    const code = body.codePointAt(i - 1) as number;
                    out += String.fromCodePoint(code);
                    if (code > 0xffff) i++;
                }
        }
        run = i;
    }
    return out + body.slice(run);
}

// ── `.snap` files ───────────────────────────────────────────────────────────────────────────────

/** Reads `exports[<string>] = <string>;` statements of `fileBuf` into `values` (`parse_file`). */
function parseFile(): void {
    if (snapshots.fileBuf.length === 0) return;
    const text = Buffer.concat(snapshots.fileBuf).toString("utf8");
    try {
        // Compiles (never runs) the file. Bun's parser fails with an error the matcher reports
        // as "Failed to snapshot value".
        new Function("exports", text);
    } catch {
        throw new SnapshotError("other");
    }
    const scanner = new Scanner(text);
    let depth = 0;
    let boundary = true;
    let token = scanner.next(0);
    while (token.kind !== Tok.Eof) {
        if (depth === 0 && token.kind === Tok.Ident && token.text === "exports" && (boundary || token.newlineBefore)) {
            const entry = readExport(scanner, token);
            if (entry !== undefined) snapshots.values.set(entry[0], entry[1]);
        }
        if (token.kind === Tok.Punct) {
            if (token.text === "(" || token.text === "[" || token.text === "{") depth++;
            else if (token.text === ")" || token.text === "]" || token.text === "}") depth--;
        }
        boundary = token.kind === Tok.Punct && (token.text === ";" || token.text === "}");
        token = scanner.next(token.end);
    }
}

/** `exports[<string>] = <string>` starting at the `exports` token, as `[key, value]`. */
function readExport(scanner: Scanner, exportsToken: Token): [string, string] | undefined {
    const text = scanner.text;
    const open = scanner.next(exportsToken.end);
    if (open.text !== "[" || open.kind !== Tok.Punct) return undefined;
    const key = scanner.next(open.end);
    if (!(key.kind === Tok.Str || (key.kind === Tok.Template && !key.substitutions))) return undefined;
    const close = scanner.next(key.end);
    if (close.kind !== Tok.Punct || close.text !== "]") return undefined;
    const assign = scanner.next(close.end);
    if (assign.kind !== Tok.Punct || assign.text !== "=") return undefined;
    const value = scanner.next(assign.end);
    if (!(value.kind === Tok.Str || (value.kind === Tok.Template && !value.substitutions))) return undefined;
    const after = scanner.next(value.end);
    // The value must be the whole right-hand side: the statement ends, or a new one starts on the
    // next line (automatic semicolon insertion).
    const ends =
        after.kind === Tok.Eof ||
        (after.kind === Tok.Punct && (after.text === ";" || after.text === "}")) ||
        (after.newlineBefore &&
            ((after.kind === Tok.Ident && after.text !== "in" && after.text !== "instanceof") ||
                after.kind === Tok.Str ||
                after.kind === Tok.Number ||
                (after.kind === Tok.Punct && ["++", "--", "{", "!", "~"].includes(after.text))));
    // Rewind so the caller's statement scan sees every token after `exports`.
    scanner.reset(exportsToken);
    if (!ends) return undefined;
    return [
        cookString(text.slice(key.start, key.end)),
        cookString(text.slice(value.start, value.end)),
    ];
}

function errnoCode(error: unknown): string {
    const code = (error as { code?: unknown } | null)?.code;
    return typeof code === "string" ? code : "EUNKNOWN";
}

/** Writes and closes the current `.snap` file (`write_snapshot_file`). */
function writeSnapshotFile(): void {
    const current = snapshots.current;
    if (current === undefined) return;
    snapshots.current = undefined;
    const contents = Buffer.concat(snapshots.fileBuf);
    try {
        fs.writeSync(current.fd, contents, 0, contents.length, 0);
        fs.closeSync(current.fd);
        // x2's node:fs has no ftruncateSync; truncating by path is the same once written.
        fs.truncateSync(current.path, contents.length);
    } catch {
        throw new SnapshotError("write");
    }
    snapshots.fileBuf = [];
    snapshots.values.clear();
    snapshots.counts.clear();
}

/** Opens (creating) the `.snap` file of `testFile` and reads its snapshots (`get_snapshot_file`). */
function getSnapshotFile(testFile: string): void {
    if (snapshots.current !== undefined && snapshots.current.testFile === testFile) return;
    writeSnapshotFile();

    const slash = testFile.lastIndexOf("/");
    const dirPath = testFile.slice(0, slash + 1);
    const filename = testFile.slice(slash + 1);
    if (snapshots.snapshotDirPath !== dirPath) {
        try {
            fs.mkdirSync(dirPath + SNAPSHOTS_DIR_NAME, 0o777);
        } catch (error) {
            if (errnoCode(error) !== "EEXIST") throw new SnapshotError("mkdir");
        }
        snapshots.snapshotDirPath = dirPath;
    }

    const path = `${dirPath}${SNAPSHOTS_DIR_NAME}${filename}.snap`;
    let fd: number;
    try {
        // Not O_TRUNC: a run that exits before the write must leave the old contents.
        fd = fs.openSync(path, fs.constants.O_CREAT | fs.constants.O_RDWR, 0o644);
    } catch {
        throw new SnapshotError("open");
    }

    if (state.updateSnapshots) {
        snapshots.fileBuf.push(Buffer.from(FILE_HEADER));
    } else {
        let contents: Buffer;
        try {
            const length = fs.fstatSync(fd).size;
            contents = Buffer.alloc(length);
            let read = 0;
            while (read < length) {
                const n = fs.readSync(fd, contents, read, length - read, read);
                if (n === 0) break;
                read += n;
            }
        } catch {
            fs.closeSync(fd);
            throw new SnapshotError("other");
        }
        snapshots.fileBuf.push(contents.length === 0 ? Buffer.from(FILE_HEADER) : contents);
    }

    try {
        parseFile();
    } catch (error) {
        // A malformed file is not loaded: the next file must not start from its bytes.
        fs.closeSync(fd);
        snapshots.fileBuf = [];
        snapshots.values.clear();
        throw error;
    }
    snapshots.current = { testFile, path, fd };
}

/** The snapshot name of the running test (`Expect.get_snapshot_name`). */
function snapshotName(test: RunningTest, hint: string): string {
    const path = test.path;
    const testName = path.length > 0 ? path[path.length - 1] : "(unnamed)";
    let name = "";
    for (let i = 0; i < path.length - 1; i++) {
        if (path[i] !== "") name += `${path[i]} `;
    }
    name += testName;
    if (hint !== "") name += `: ${hint}`;
    return wellFormed(name);
}

/** Counts a snapshot and returns its name and counter (`add_count`); `undefined` when no test
 * is running (Bun's `SnapshotInConcurrentGroup`). */
function addCount(hint: string): [string, number] | undefined {
    snapshots.total++;
    const test = state.test;
    if (test === undefined) return undefined;
    const name = snapshotName(test, hint);
    const count = (snapshots.counts.get(name) ?? 0) + 1;
    snapshots.counts.set(name, count);
    return [name, count];
}

/**
 * Compares `value` with the stored snapshot of the running test (`Expect::snapshot` with the
 * storage of `Snapshots::get_or_put`), recording it when it is new. `hint` is the
 * `toMatchSnapshot(hint)` argument, `""` without one. Throws Bun's errors for snapshot files that
 * cannot be made, opened, written or parsed, for new snapshots in CI, and when no test is running.
 */
export function matchSnapshot(value: unknown, hint: string): SnapshotMatch {
    const testFile = state.file;
    if (testFile === undefined) throw new Error("Snapshot matchers cannot be used outside of a test");
    const actual = serialize(value);
    try {
        getSnapshotFile(testFile);
    } catch (error) {
        if (!(error instanceof SnapshotError)) throw error;
        switch (error.kind) {
            case "mkdir":
                throw new Error(`Failed to make snapshot directory for test file: ${testFile}`);
            case "open":
                throw new Error(`Failed to open snapshot file for test file: ${testFile}`);
            case "write":
                throw new Error(`Failed write to snapshot file: ${testFile}`);
            default:
                throw new Error(`Failed to snapshot value: ${inspect(value)}`);
        }
    }

    const counted = addCount(hint);
    if (counted === undefined) throw new Error("Snapshot matchers are not supported in concurrent tests");
    const nameWithCounter = `${counted[0]} ${counted[1]}`;

    const saved = snapshots.values.get(nameWithCounter);
    if (saved !== undefined) {
        if (saved === actual) {
            snapshots.passed++;
            return { pass: true, expected: saved, actual };
        }
        snapshots.failed++;
        return { pass: false, expected: saved, actual };
    }

    // Snapshot creation is off in CI unless --update-snapshots is used.
    if (state.ci && !state.updateSnapshots) {
        throw new Error(
            "Snapshot creation is disabled in CI environments unless --update-snapshots is used\n" +
                "To override, set the environment variable CI=false.\n\n" +
                `Snapshot name: "${nameWithCounter}"\nReceived: ${actual}`,
        );
    }

    snapshots.fileBuf.push(
        Buffer.from(`\nexports[\`${escapeBacktick(nameWithCounter)}\`] = \`${escapeBacktick(actual)}\`;\n`),
    );
    snapshots.added++;
    snapshots.values.set(nameWithCounter, actual);
    return { pass: true, expected: undefined, actual };
}

// ── inline snapshots ────────────────────────────────────────────────────────────────────────────

interface TrimResult {
    trimmed: string;
    startIndent: string | undefined;
    endIndent: string | undefined;
}

function isBlank(c: string): boolean {
    return c === " " || c === "\t";
}

function indentLength(text: string, max: number): number {
    let i = 0;
    while (i < max && isBlank(text[i])) i++;
    return i;
}

/** Removes the indentation of a multi-line inline snapshot written as
 * `` `\n    line\n    line\n  ` `` (`trim_leading_whitespace_for_inline_snapshot`). */
function trimLeadingWhitespace(str: string): TrimResult {
    const giveUp1: TrimResult = { trimmed: str, startIndent: undefined, endIndent: undefined };
    const firstNewline = str.indexOf("\n");
    if (firstNewline < 0) return giveUp1;
    for (let i = 0; i < firstNewline; i++) if (!isBlank(str[i])) return giveUp1;
    let src = str.slice(firstNewline + 1);

    const indentLen = indentLength(src, src.length);
    const indent = src.slice(0, indentLen);
    const giveUp2: TrimResult = { trimmed: str, startIndent: indent, endIndent: indent };
    if (indentLen === 0) return giveUp2;
    let out = "\n";
    src = src.slice(indentLen);
    const newline = src.indexOf("\n");
    if (newline < 0) return giveUp2;
    out += src.slice(0, newline + 1);
    src = src.slice(newline + 1);

    while (src.length > 0) {
        const maxIndentLen = Math.min(src.length, indentLen);
        const lineIndentLen = indentLength(src, maxIndentLen);
        src = src.slice(lineIndentLen);
        if (lineIndentLen < maxIndentLen) {
            if (src.length === 0) break;
            if (src[0] === "\n") {
                // A shorter line is fine when it is empty.
                out += "\n";
                src = src.slice(1);
                continue;
            }
            return giveUp2;
        }
        const lineNewline = src.indexOf("\n");
        if (lineNewline < 0) {
            // The last line must be all whitespace.
            for (const c of src) if (!isBlank(c)) return giveUp2;
            break;
        }
        out += src.slice(0, lineNewline + 1);
        src = src.slice(lineNewline + 1);
    }
    const lastNewline = str.lastIndexOf("\n");
    const endIndent = str.slice(lastNewline + 1);
    for (const c of endIndent) if (!isBlank(c)) return giveUp2;
    return { trimmed: out, startIndent: indent, endIndent };
}

/** Bun's `{}` substitution into a `pretty_fmt` template: only the template is rendered. */
function renderTemplate(template: string, ...args: string[]): string {
    const parts = template.split("{}");
    let out = prettyFmt(parts[0], state.colors);
    for (let i = 1; i < parts.length; i++) out += args[i - 1] + prettyFmt(parts[i], state.colors);
    return out;
}

/** Rust's `{:?}` of a byte string: quoted, with `"`, `\` and control characters escaped. */
function debugQuote(text: string): string {
    let out = '"';
    for (const c of text) {
        const code = c.codePointAt(0) as number;
        if (c === '"') out += '\\"';
        else if (c === "\\") out += "\\\\";
        else if (c === "\n") out += "\\n";
        else if (c === "\r") out += "\\r";
        else if (c === "\t") out += "\\t";
        else if (c === "\0") out += "\\0";
        else if (code < 0x20 || code === 0x7f || (code >= 0x80 && code <= 0x9f)) out += `\\u{${code.toString(16)}}`;
        else out += c;
    }
    return `${out}"`;
}

/** Where the matcher was called from (`CallFrame::get_caller_src_loc`): the first stack frame
 * outside `bun:test` (this module's directory, the `bun:test` module, builtin modules). Columns
 * point at the start of the call expression. */
function callerLocation(): [string, number, number] {
    const limit = Error.stackTraceLimit;
    // Raised for this one capture so the stack reaches past the matcher frames to the caller
    // whatever limit the test set, then restored; a test may have made it read-only.
    try {
        Error.stackTraceLimit = 200;
    } catch {}
    const frames = parseStack(String(new Error().stack ?? ""));
    try {
        Error.stackTraceLimit = limit;
    } catch {}
    if (frames.length === 0) return ["", 0, 0];
    const own = frames[0].file;
    const ownDir = own.slice(0, own.lastIndexOf("/") + 1);
    for (const { file, line, column } of frames) {
        const runner =
            file.startsWith(ownDir) ||
            file.endsWith("/bun/test.ts") ||
            file.startsWith("internal:") ||
            file.startsWith("bun:") ||
            file === "native";
        if (!runner) return [file, line, column];
    }
    return ["", 0, 0];
}

function samePath(a: string, b: string): boolean {
    if (a === b) return true;
    try {
        return fs.realpathSync(a) === fs.realpathSync(b);
    } catch {
        return false;
    }
}

/**
 * Counts an inline snapshot towards the snapshot total and the running test's snapshot counter
 * (Bun's `inline_snapshot` does `add_count(b"")` before it checks property matchers). Call it
 * once per inline-snapshot matcher call, before `matchInlineSnapshot`.
 */
export function countInlineSnapshot(): void {
    addCount("");
}

/**
 * Compares `value` with the inline snapshot `inline` (the matcher's string argument, `undefined`
 * without one) and records a rewrite of the call site when it is missing, or mismatching under
 * `--update-snapshots` (`Expect::inline_snapshot`). `kind` is the matcher name searched for at
 * the call site; `hasMatchers` whether it was given property matchers.
 */
export function matchInlineSnapshot(
    value: unknown,
    inline: string | undefined,
    hasMatchers: boolean,
    kind: "toMatchInlineSnapshot" | "toThrowErrorMatchingInlineSnapshot",
): SnapshotMatch {
    const actual = serialize(value);
    let startIndent: string | undefined;
    let endIndent: string | undefined;
    if (inline !== undefined) {
        const trim = trimLeadingWhitespace(wellFormed(inline));
        if (actual === trim.trimmed) {
            snapshots.passed++;
            return { pass: true, expected: trim.trimmed, actual };
        }
        if (!state.updateSnapshots) {
            snapshots.failed++;
            return { pass: false, expected: trim.trimmed, actual };
        }
        snapshots.passed++;
        startIndent = trim.startIndent;
        endIndent = trim.endIndent;
    }

    if (state.ci && !state.updateSnapshots) {
        // Only new snapshots get here: mismatches under --update-snapshots fail above.
        return {
            pass: false,
            expected: undefined,
            actual,
            matcherError: renderTemplate(
                "\n\n<b>Matcher error<r>: Inline snapshot creation is disabled in CI environments unless --update-snapshots is used.\nTo override, set the environment variable CI=false.\n\nReceived: {}",
                actual,
            ),
        };
    }
    const testFile = state.file;
    if (testFile === undefined) {
        return {
            pass: false,
            expected: undefined,
            actual,
            matcherError: renderTemplate("\n\n<b>Matcher error<r>: Snapshot matchers cannot be used outside of a test\n"),
        };
    }

    const [file, line, col] = callerLocation();
    if (!samePath(file, testFile)) {
        return {
            pass: false,
            expected: undefined,
            actual,
            matcherError: renderTemplate(
                "\n\n<b>Matcher error<r>: Inline snapshot matchers must be called from the test file:\n  Expected to be called from file: <green>{}<r>\n  {} called from file: <red>{}<r>\n",
                debugQuote(testFile),
                kind,
                debugQuote(file),
            ),
        };
    }

    let list = snapshots.inlineSnapshotsToWrite.get(testFile);
    if (list === undefined) {
        list = [];
        snapshots.inlineSnapshotsToWrite.set(testFile, list);
    }
    list.push({
        line,
        col,
        value: actual,
        hasMatchers,
        isAdded: inline === undefined,
        kind,
        startIndent,
        endIndent,
    });
    return { pass: true, expected: undefined, actual };
}

// ── inline snapshot rewriting ───────────────────────────────────────────────────────────────────

/** String index of a 1-based line and code-point column (`Error().stack` positions). */
function lineColToIndex(text: string, line: number, col: number): number | undefined {
    let i = 0;
    for (let l = 1; l < line; l++) {
        while (i < text.length && !isLineTerminator(text.charCodeAt(i))) i++;
        if (i >= text.length) return undefined;
        if (text.charCodeAt(i) === 0x0d && text.charCodeAt(i + 1) === 0x0a) i++;
        i++;
    }
    for (let c = 1; c < col; c++) {
        if (i >= text.length || isLineTerminator(text.charCodeAt(i))) return undefined;
        const code = text.charCodeAt(i);
        i += code >= 0xd800 && code <= 0xdbff && i + 1 < text.length ? 2 : 1;
    }
    return i;
}

/**
 * Where JSC's caller location of a matcher call starting at `start` points: the `kind`
 * identifier of the first `.kind(` in the call chain, else the callee of the last member call
 * (the expression inside `[…]` for a computed member), else `start`.
 */
function matcherPosition(text: string, start: number, kind: string): number {
    const scanner = new Scanner(text);
    type Candidate = { pos: number; name: string | undefined };
    const candidates: Candidate[] = [];
    let member: Candidate | undefined;
    // "start": nothing read; "operand": a complete operand; "dot": after `.`/`?.`; "new": after `new`.
    let mode: "start" | "operand" | "dot" | "optional" | "new" = "start";
    let i = start;
    for (;;) {
        const token = scanner.next(i);
        if (token.kind === Tok.Ident || token.kind === Tok.PrivateName) {
            if (mode === "dot" || mode === "optional") {
                member = { pos: token.start, name: token.text };
                mode = "operand";
            } else if (mode === "start" || mode === "new") {
                member = undefined;
                mode = token.text === "new" || token.text === "await" ? "new" : "operand";
            } else {
                break;
            }
            i = token.end;
            continue;
        }
        if (token.kind === Tok.Punct) {
            const p = token.text;
            if (p === "." && mode === "operand") {
                member = undefined;
                mode = "dot";
            } else if (p === "?." && mode === "operand") {
                mode = "optional";
            } else if (p === "(") {
                if ((mode === "operand" || mode === "optional") && member !== undefined) candidates.push(member);
                else if (mode !== "start" && mode !== "new" && mode !== "operand" && mode !== "optional") break;
                member = undefined;
                mode = "operand";
                i = scanner.skipGroup(token.start);
                continue;
            } else if (p === "[") {
                const end = scanner.skipGroup(token.start);
                if (mode === "operand" || mode === "optional") {
                    member = { pos: scanner.skipTrivia(token.end), name: undefined };
                } else if (mode === "start" || mode === "new") {
                    member = undefined;
                } else {
                    break;
                }
                mode = "operand";
                i = end;
                continue;
            } else if (p === "!" && mode === "operand") {
                // TypeScript's non-null assertion.
            } else if (p === "<" && mode === "operand") {
                // TypeScript type arguments: `expect<T>(value)`.
                const end = skipTypeArguments(scanner, token);
                if (end === undefined) break;
                i = end;
                continue;
            } else {
                break;
            }
            i = token.end;
            continue;
        }
        if (token.kind === Tok.Template) {
            if (mode !== "operand" && mode !== "start") break;
            member = undefined;
            mode = "operand";
            i = token.end;
            continue;
        }
        if ((token.kind === Tok.Str || token.kind === Tok.Number || token.kind === Tok.Regex) && mode === "start") {
            mode = "operand";
            i = token.end;
            continue;
        }
        break;
    }
    for (const candidate of candidates) if (candidate.name === kind) return candidate.pos;
    if (candidates.length > 0) return candidates[candidates.length - 1].pos;
    return start;
}

/** The index after `<…>` type arguments followed by `(`, or `undefined` if `<` is an operator. */
function skipTypeArguments(scanner: Scanner, open: Token): number | undefined {
    let depth = 0;
    let i = open.start;
    for (;;) {
        const token = scanner.next(i);
        if (token.kind === Tok.Eof) return undefined;
        if (token.kind === Tok.Punct) {
            if (token.text === "<") depth++;
            else if (token.text === ">") depth--;
            else if (token.text === ">>") depth -= 2;
            else if (token.text === ">>>") depth -= 3;
            else if (token.text === "(" || token.text === "[" || token.text === "{") {
                i = scanner.skipGroup(token.start);
                continue;
            } else if (!["|", "&", ",", ".", "=>", "?", ":", "-", "...", "]"].includes(token.text)) return undefined;
            if (depth <= 0) {
                if (depth < 0) return undefined;
                const after = scanner.next(token.end);
                scanner.reset(token);
                return after.kind === Tok.Punct && after.text === "(" ? token.end : undefined;
            }
        }
        i = token.end;
    }
}

/** A diagnostic of the inline-snapshot writer (`Log.add_error_fmt`); `loc` is a string index. */
interface LogMessage {
    text: string;
    loc: number;
}

/** Terminal width of one code point, as Bun's `visible::width` counts it. */
function codePointWidth(c: number): number {
    if (c < 0x20 || (c >= 0x7f && c < 0xa0)) return 0;
    if (
        (c >= 0x300 && c <= 0x36f) ||
        (c >= 0x1ab0 && c <= 0x1aff) ||
        (c >= 0x1dc0 && c <= 0x1dff) ||
        (c >= 0x200b && c <= 0x200f) ||
        (c >= 0x20d0 && c <= 0x20ff) ||
        (c >= 0xfe00 && c <= 0xfe0f) ||
        (c >= 0xfe20 && c <= 0xfe2f)
    ) {
        return 0;
    }
    if (
        (c >= 0x1100 && c <= 0x115f) ||
        (c >= 0x2e80 && c <= 0x303e) ||
        (c >= 0x3041 && c <= 0x33ff) ||
        (c >= 0x3400 && c <= 0x4dbf) ||
        (c >= 0x4e00 && c <= 0x9fff) ||
        (c >= 0xa000 && c <= 0xa4cf) ||
        (c >= 0xac00 && c <= 0xd7a3) ||
        (c >= 0xf900 && c <= 0xfaff) ||
        (c >= 0xfe30 && c <= 0xfe4f) ||
        (c >= 0xff00 && c <= 0xff60) ||
        (c >= 0xffe0 && c <= 0xffe6) ||
        (c >= 0x1f300 && c <= 0x1f64f) ||
        (c >= 0x1f900 && c <= 0x1f9ff) ||
        (c >= 0x20000 && c <= 0x3fffd)
    ) {
        return 2;
    }
    return 1;
}

/** A source line as diagnostics show it: control characters other than tabs escaped. */
function printable(line: string): string {
    let out = "";
    for (let i = 0; i < line.length; ) {
        const c = line.codePointAt(i) as number;
        const width = c > 0xffff ? 2 : 1;
        if (c === 0) out += "\0";
        else if (c === 0x09) out += "\t";
        else if (c === 0x0a) out += "\n";
        else if (c === 0x0d) out += line.charCodeAt(i + 1) === 0x0a ? "\r" : "\\r";
        else if (c < 0x20 || c === 0x7f) out += `\\x${c.toString(16).padStart(2, "0")}`;
        else if ((c >= 0x80 && c <= 0x9f) || (c >= 0x2028 && c <= 0x202e) || (c >= 0x2066 && c <= 0x2069)) {
            out += `\\u${c.toString(16).padStart(4, "0")}`;
        } else out += String.fromCodePoint(c);
        i += width;
    }
    return out;
}

/** Columns the first `units` UTF-16 code units of `line` take once printed (`width_before`). */
function widthBefore(line: string, units: number): number {
    const before = line.slice(0, Math.min(units, line.length));
    const pastTheEnd = Math.max(0, units - before.length);
    const shown = printable(before);
    let ascii = true;
    for (let i = 0; i < line.length && ascii; i++) ascii = line.charCodeAt(i) < 0x80;
    if (ascii) return shown.length + pastTheEnd;
    let width = 0;
    for (const c of shown) width += c === "\t" ? 1 : codePointWidth(c.codePointAt(0) as number);
    return width + pastTheEnd;
}

/** Renders one diagnostic the way Bun's `Msg.write_format` does for an error with a location. */
function formatMessage(path: string, contents: Buffer, message: LogMessage, text: string): string {
    const colors = state.colors;
    const B = colors ? "\x1b[1m" : "";
    const RED = colors ? "\x1b[31m" : "";
    const R = colors ? "\x1b[0m" : "";
    const D = colors ? "\x1b[2m" : "";
    const CYAN = colors ? "\x1b[36m" : "";
    const YELLOW = colors ? "\x1b[33m" : "";

    // `Source::init_error_position`: line and UTF-16 column of the byte offset.
    const loc = Buffer.byteLength(text.slice(0, message.loc), "utf8");
    const offset = Math.min(loc, Math.max(contents.length, 1) - 1);
    const upTo = contents.subarray(0, offset).toString("utf8");
    let lineCount = 1;
    let column = 1;
    let lineStart = 0;
    let prev = 0;
    let byte = 0;
    for (const ch of upTo) {
        const c = ch.codePointAt(0) as number;
        const width = Buffer.byteLength(ch, "utf8");
        if (c === 0x0a) {
            column = 1;
            lineStart = byte + width;
            if (prev !== 0x0d) lineCount++;
        } else if (c === 0x0d) {
            column = 0;
            lineStart = byte + width;
            lineCount++;
        } else if (c === 0x2028 || c === 0x2029) {
            lineStart = byte + width;
            lineCount++;
            column = 1;
        } else {
            column += c > 0xffff ? 2 : 1;
        }
        prev = c;
        byte += width;
    }
    if (lineStart > 0) lineStart--;
    let lineEnd = contents.length;
    for (let k = offset; k < contents.length; k++) {
        const b = contents[k];
        if (b === 0x0a || b === 0x0d || (b === 0xe2 && contents[k + 1] === 0x80 && (contents[k + 2] === 0xa8 || contents[k + 2] === 0xa9))) {
            lineEnd = k;
            break;
        }
    }
    let fullLine = contents.subarray(lineStart, lineEnd);
    const offsetInLine = Math.min(Math.max(0, offset - lineStart), fullLine.length);
    if (fullLine.length > 80 + offsetInLine) {
        let lo = Math.max(0, offsetInLine - 40);
        let hi = Math.min(offsetInLine + 80, fullLine.length);
        while (lo > 0 && (fullLine[lo] & 0xc0) === 0x80) lo--;
        while (hi < fullLine.length && (fullLine[hi] & 0xc0) === 0x80) hi++;
        fullLine = fullLine.subarray(lo, hi);
    }
    const lineText = fullLine
        .toString("utf8")
        .replace(/^[\n\r]+/, "")
        .replace(/[ \r\n\t]+$/, "")
        .replace(/^[\n\r]+/, "");

    let out = "";
    if (column > 0 && lineText.length > 0) {
        let caret = widthBefore(lineText, column - 1);
        out += `${B}${lineCount} | ${R}${highlightJavaScript(printable(lineText), colors)}\n`;
        caret += String(lineCount).length + " | ".length;
        out += " ".repeat(caret);
        out += colors ? `${B}${RED}${B}^\x1b[0m\n` : "^\n";
    }
    out += `${RED}error${R}${D}: ${R}${B}${message.text}${R}`;
    out += `\n    ${D}at ${R}${CYAN}${printable(path).replace(/\n/g, "\\n")}${R}`;
    out += `${D}:${R}${YELLOW}${lineCount}${R}${D}:${R}${YELLOW}${column}${R}`;
    return out;
}

/** Prints a file's diagnostics to stderr (`Log.print`). */
function printLog(path: string, contents: Buffer, text: string, messages: LogMessage[]): void {
    const parts = messages.map((message) => formatMessage(path, contents, message, text));
    process.stderr.write(`${parts.join("\n\n")}\n`);
}

/** The range of the call's arguments to replace (`[start, end)` string indexes) and whether the
 * new literal needs a `, ` before it; or a diagnostic. */
type UpdateRange = { start: number; end: number; preComma: boolean } | LogMessage;

/** Finds what to replace in `kind(…)` whose name starts at `at` (the argument parsing of
 * `write_inline_snapshots`). */
function updateRange(scanner: Scanner, at: number, ils: InlineSnapshotToWrite): UpdateRange {
    scanner.reset({ kind: Tok.Ident, start: at, end: at + ils.kind.length, text: ils.kind, newlineBefore: false });
    const open = scanner.next(at + ils.kind.length);
    if (open.kind !== Tok.Punct || open.text !== "(") {
        return { text: `Expected "(" but found ${describeToken(scanner, open)}`, loc: open.start };
    }
    let token = scanner.next(open.end);
    const afterOpenParen = token.start;
    if (token.kind === Tok.Punct && token.text === ")") {
        if (ils.hasMatchers) {
            return { text: "Failed to update inline snapshot: Snapshot has matchers and yet has no arguments", loc: token.start };
        }
        return { start: afterOpenParen, end: token.start, preComma: false };
    }
    if (token.kind === Tok.Punct && token.text === "...") {
        return { text: "Failed to update inline snapshot: Spread is not allowed", loc: token.start };
    }

    const expr1 = token;
    const beforeExpr = token.start;
    token = scanner.skipExpression(token);
    const afterExpr = token.start;
    const expr1IsString = stringLiteralAt(new Scanner(scanner.text), expr1, token);

    let isOneArg = false;
    if (token.kind === Tok.Punct && token.text === ",") {
        token = scanner.next(token.end);
        if (token.kind === Tok.Punct && token.text === ")") isOneArg = true;
    } else {
        isOneArg = true;
    }
    const afterComma = token.start;

    if (isOneArg) {
        if (token.kind !== Tok.Punct || token.text !== ")") {
            return { text: `Expected ")" but found ${describeToken(scanner, token)}`, loc: token.start };
        }
        if (ils.hasMatchers) return { start: afterExpr, end: afterComma, preComma: true };
        if (!expr1IsString) {
            return { text: "Failed to update inline snapshot: Argument must be a string literal", loc: expr1.start };
        }
        return { start: beforeExpr, end: afterExpr, preComma: false };
    }

    if (token.kind === Tok.Punct && token.text === "...") {
        return { text: "Failed to update inline snapshot: Spread is not allowed", loc: token.start };
    }

    const expr2 = token;
    const beforeExpr2 = token.start;
    token = scanner.skipExpression(token);
    const afterExpr2 = token.start;

    if (!ils.hasMatchers) {
        return {
            text: "Failed to update inline snapshot: Snapshot does not have matchers and yet has two arguments",
            loc: token.start,
        };
    }
    if (!stringLiteralAt(new Scanner(scanner.text), expr2, token)) {
        return { text: "Failed to update inline snapshot: Argument must be a string literal", loc: expr2.start };
    }
    if (token.kind === Tok.Punct && token.text === ",") token = scanner.next(token.end);
    if (token.kind !== Tok.Punct || token.text !== ")") {
        return { text: "Failed to update inline snapshot: Snapshot expects at most two arguments", loc: token.start };
    }
    return { start: beforeExpr2, end: afterExpr2, preComma: false };
}

/** A token as Bun's lexer names it in "Expected … but found …". */
function describeToken(scanner: Scanner, token: Token): string {
    if (token.kind === Tok.Eof) return "end of file";
    return `"${scanner.text.slice(token.start, token.end)}"`;
}

/** Rewrites the inline snapshots recorded for one test file; returns whether it succeeded. */
function writeInlineSnapshotsOfFile(testFile: string, entries: InlineSnapshotToWrite[]): boolean {
    let fd: number;
    try {
        fd = fs.openSync(testFile, "r+");
    } catch (error) {
        const message = { text: `Failed to update inline snapshot: Failed to open file: ${errnoCode(error)}`, loc: 0 };
        printLog(testFile, Buffer.alloc(0), "", [message]);
        return false;
    }
    try {
        return rewriteFile(testFile, fd, entries);
    } finally {
        fs.closeSync(fd);
    }
}

function rewriteFile(testFile: string, fd: number, entries: InlineSnapshotToWrite[]): boolean {
    const length = fs.fstatSync(fd).size;
    const contents = Buffer.alloc(length);
    let read = 0;
    while (read < length) {
        const n = fs.readSync(fd, contents, read, length - read, read);
        if (n === 0) break;
        read += n;
    }
    const text = contents.toString("utf8");
    const messages: LogMessage[] = [];

    // 1. Where each call's matcher name is (JSC's caller location), sorted like Bun sorts by line/column.
    type Located = { ils: InlineSnapshotToWrite; pos: number | undefined; order: number };
    const located: Located[] = entries.map((ils, order) => {
        const start = lineColToIndex(text, ils.line, ils.col);
        return { ils, pos: start === undefined ? undefined : matcherPosition(text, start, ils.kind), order };
    });
    located.sort((a, b) => {
        if (a.pos === undefined || b.pos === undefined) {
            if (a.pos !== b.pos) return a.pos === undefined ? 1 : -1;
            return a.ils.line - b.ils.line || a.ils.col - b.ils.col || a.order - b.order;
        }
        return a.pos - b.pos || a.order - b.order;
    });

    // 2. Replace each call's snapshot argument.
    let resultText = "";
    let uncommittedSegmentEnd = 0;
    let lastPos = 0;
    let lastValue = "";
    const scanner = new Scanner(text);
    for (const { ils, pos } of located) {
        if (pos === lastPos) {
            if (ils.value !== lastValue) {
                messages.push({
                    text:
                        "Failed to update inline snapshot: Multiple inline snapshots on the same line must all have the same value:\n" +
                        printDiff(ils.value, lastValue, false, state.colors, state.agent),
                    loc: uncommittedSegmentEnd,
                });
            }
            continue;
        }
        if (pos === undefined) {
            messages.push({
                text: `Failed to update inline snapshot: Ln ${ils.line}, Col ${ils.col} not found`,
                loc: uncommittedSegmentEnd,
            });
            continue;
        }
        lastPos = pos;
        lastValue = ils.value;

        if (!text.startsWith(ils.kind, pos)) {
            messages.push({ text: `Failed to update inline snapshot: Could not find '${ils.kind}' here`, loc: pos });
            continue;
        }
        const range = updateRange(scanner, pos, ils);
        if ("text" in range) {
            messages.push(range);
            continue;
        }
        if (range.end < range.start || range.start < uncommittedSegmentEnd) {
            messages.push({ text: "Failed to update inline snapshot: Did not advance.", loc: range.start });
            continue;
        }

        resultText += text.slice(uncommittedSegmentEnd, range.start);
        uncommittedSegmentEnd = range.end;

        // Keep the existing indentation, else indent like the call's line plus two spaces.
        let needsMoreSpaces = false;
        let startIndent = ils.startIndent;
        if (startIndent === undefined) {
            const lineStart = text.lastIndexOf("\n", range.start - 1) + 1;
            let k = lineStart;
            while (k < range.start && isBlank(text[k])) k++;
            startIndent = text.slice(lineStart, k);
            needsMoreSpaces = true;
        }

        let reIndented = ils.value;
        if (ils.value.startsWith("\n")) {
            reIndented = "\n";
            let source = ils.value.slice(1);
            while (source.length > 0) {
                const newline = source.indexOf("\n");
                const next = newline < 0 ? source.length : newline + 1;
                const segment = source.slice(0, next);
                if (segment !== "\n") {
                    reIndented += startIndent;
                    if (needsMoreSpaces) reIndented += "  ";
                }
                reIndented += segment;
                source = source.slice(next);
            }
            reIndented += ils.endIndent ?? startIndent;
        }

        if (range.preComma) resultText += ", ";
        resultText += `\`${escapeBacktick(reIndented)}\``;
        if (ils.isAdded) snapshots.added++;
    }
    resultText += text.slice(uncommittedSegmentEnd);

    if (messages.length > 0) {
        printLog(testFile, contents, text, messages);
        return false;
    }

    // 3. Write the file back.
    const output = Buffer.from(resultText, "utf8");
    try {
        fs.writeSync(fd, output, 0, output.length, 0);
        if (output.length < contents.length) fs.truncateSync(testFile, output.length);
    } catch (error) {
        const message = { text: `Failed to update inline snapshot: Write file error: ${errnoCode(error)}`, loc: 0 };
        printLog(testFile, contents, text, [message]);
        return false;
    }
    return true;
}

/**
 * Writes what the run recorded (Bun does this once, after the last file and before the summary):
 * rewrites the inline-snapshot call sites of every test file, printing Bun's diagnostics for the
 * ones it cannot rewrite, then writes the open `.snap` file. Returns `false` when an inline
 * rewrite failed (the run then exits with code 1).
 */
export function flush(): boolean {
    let success = true;
    for (const [testFile, entries] of snapshots.inlineSnapshotsToWrite) {
        if (!writeInlineSnapshotsOfFile(testFile, entries)) success = false;
    }
    snapshots.inlineSnapshotsToWrite.clear();
    try {
        writeSnapshotFile();
    } catch (error) {
        if (!(error instanceof SnapshotError)) throw error;
        throw new Error("Failed to write snapshot file");
    }
    return success;
}

/** The run-wide snapshot numbers the summary prints. */
export function snapshotCounts(): SnapshotCounts {
    return {
        total: snapshots.total,
        passed: snapshots.passed,
        failed: snapshots.failed,
        added: snapshots.added,
    };
}

/** Restarts every test's snapshot counter at 0, so a retried or repeated test matches the same
 * snapshot names again (`Snapshots::reset_counts`). */
export function resetCounts(): void {
    for (const name of snapshots.counts.keys()) snapshots.counts.set(name, 0);
}
