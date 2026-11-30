// internal:bun/print-error — Bun's printing of a thrown value as `bun test` shows it
// (VirtualMachine.rs `print_error_instance_body`, `print_stack_trace`): the source lines up
// to the throwing line with a caret under its column, `name: message`, then the stack frames.
// Also Bun's quick JavaScript syntax highlighter for those source lines (bun_core fmt.rs
// `QuickAndDirtyJavaScriptSyntaxHighlighter`).

import { readFileSync } from "node:fs";
import { relative } from "node:path";
import { prettyFmt } from "internal:bun/pretty-fmt";
import { SafeMapOf } from "internal:primordials";

/** A JS value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

const RESET = "\x1b[0m";

const enum Color {
    Magenta = "\x1b[35m",
    Blue = "\x1b[34m",
    Orange = "\x1b[33m",
    Red = "\x1b[31m",
}

/** Bun's `Keywords` with their `color_code`. */
const KEYWORDS: ReadonlyMap<string, Color> = SafeMapOf<string, Color>([
    ["abstract", Color.Blue],
    ["as", Color.Blue],
    ["async", Color.Magenta],
    ["await", Color.Magenta],
    ["case", Color.Magenta],
    ["catch", Color.Magenta],
    ["class", Color.Magenta],
    ["const", Color.Magenta],
    ["continue", Color.Magenta],
    ["debugger", Color.Magenta],
    ["default", Color.Magenta],
    ["delete", Color.Red],
    ["do", Color.Magenta],
    ["else", Color.Magenta],
    ["enum", Color.Blue],
    ["export", Color.Magenta],
    ["extends", Color.Magenta],
    ["false", Color.Orange],
    ["finally", Color.Magenta],
    ["for", Color.Magenta],
    ["function", Color.Magenta],
    ["if", Color.Magenta],
    ["implements", Color.Blue],
    ["import", Color.Magenta],
    ["in", Color.Magenta],
    ["instanceof", Color.Magenta],
    ["interface", Color.Blue],
    ["let", Color.Magenta],
    ["new", Color.Magenta],
    ["null", Color.Orange],
    ["package", Color.Magenta],
    ["private", Color.Blue],
    ["protected", Color.Blue],
    ["public", Color.Blue],
    ["return", Color.Magenta],
    ["static", Color.Magenta],
    ["super", Color.Magenta],
    ["switch", Color.Magenta],
    ["this", Color.Orange],
    ["throw", Color.Magenta],
    ["break", Color.Magenta],
    ["true", Color.Orange],
    ["try", Color.Magenta],
    ["type", Color.Blue],
    ["typeof", Color.Magenta],
    ["var", Color.Magenta],
    ["void", Color.Magenta],
    ["while", Color.Magenta],
    ["with", Color.Magenta],
    ["yield", Color.Magenta],
    ["string", Color.Blue],
    ["number", Color.Blue],
    ["boolean", Color.Blue],
    ["symbol", Color.Blue],
    ["any", Color.Blue],
    ["object", Color.Blue],
    ["unknown", Color.Blue],
    ["never", Color.Blue],
    ["namespace", Color.Blue],
    ["declare", Color.Blue],
    ["readonly", Color.Blue],
    ["undefined", Color.Orange],
]);

// The highlighter only sees ASCII text (`highlightJavaScript` returns anything else unchanged).
const IDENTIFIER_START = /[A-Za-z$_]/;
const IDENTIFIER_CONTINUE = /[A-Za-z0-9$_]/;
const NUMBER_CONTINUE = /[0-9.eExXbBoO_]/;
const HEX_DIGIT = /[0-9a-fA-F_]/;

/**
 * Bun's quick JavaScript highlighter. Without colors, or for text that is empty, longer
 * than 2048 bytes or not ASCII, the text is returned unchanged.
 */
export function highlightJavaScript(code: string, colors: boolean): string {
    // biome-ignore lint/suspicious/noControlCharactersInRegex: ASCII range check
    if (!colors || code.length > 2048 || code.length === 0 || /[^\x00-\x7f]/.test(code)) return code;
    return highlight(code);
}

function highlight(source: string): string {
    let text = source;
    let out = "";
    let prevKeyword: string | undefined;
    outer: while (text.length > 0) {
        const first = text[0];
        if (IDENTIFIER_START.test(first)) {
            let i = 1;
            while (i < text.length && IDENTIFIER_CONTINUE.test(text[i])) i++;
            const word = text.slice(0, i);
            const color = KEYWORDS.get(word);
            if (color !== undefined) {
                if (word !== "as") prevKeyword = word;
                out += `${RESET}${color}${word}${RESET}`;
            } else {
                let written = false;
                if (prevKeyword === "new") {
                    prevKeyword = undefined;
                    if (text[i] === "(") {
                        out += `${RESET}\x1b[1m${word}${RESET}`;
                        written = true;
                    }
                } else if (
                    prevKeyword === "abstract" ||
                    prevKeyword === "namespace" ||
                    prevKeyword === "declare" ||
                    prevKeyword === "type" ||
                    prevKeyword === "interface"
                ) {
                    out += `${RESET}\x1b[1m\x1b[34m${word}${RESET}`;
                    prevKeyword = undefined;
                    written = true;
                } else if (prevKeyword === "import" && word === "from") {
                    out += `${RESET}${Color.Magenta}${word}${RESET}`;
                    prevKeyword = undefined;
                    written = true;
                }
                if (!written) out += word;
            }
            text = text.slice(i);
            continue;
        }
        switch (first) {
            case "0":
            case "1":
            case "2":
            case "3":
            case "4":
            case "5":
            case "6":
            case "7":
            case "8":
            case "9": {
                prevKeyword = undefined;
                let i = 1;
                if (text.length > 1 && first === "0" && (text[1] === "x" || text[1] === "X")) {
                    i++;
                    while (i < text.length && HEX_DIGIT.test(text[i])) i++;
                } else {
                    while (i < text.length && NUMBER_CONTINUE.test(text[i])) i++;
                }
                if (text[i] === "n") i++;
                out += `${RESET}\x1b[33m${text.slice(0, i)}${RESET}`;
                text = text.slice(i);
                break;
            }
            case "`":
            case '"':
            case "'": {
                prevKeyword = undefined;
                const quote = first;
                let i = 1;
                while (i < text.length && text[i] !== quote) {
                    if (quote === "`" && text[i] === "$" && text[i + 1] === "{") {
                        const curlyStart = i;
                        i += 2;
                        while (i < text.length && text[i] !== "}") {
                            if (i + 1 < text.length && text[i] === "\\") i++;
                            i++;
                        }
                        out += `${RESET}\x1b[32m${text.slice(0, curlyStart)}${RESET}`;
                        out += "${";
                        const inner = text.slice(curlyStart + 2, i);
                        if (inner.length > 0) out += highlight(inner);
                        if (text[i] === "}") {
                            out += "}";
                            i++;
                        }
                        text = text.slice(i);
                        i = 0;
                        if (text[0] === quote) {
                            out += `${RESET}\x1b[32m\`${RESET}`;
                            text = text.slice(1);
                            continue outer;
                        }
                        continue;
                    }
                    if (i + 1 < text.length && text[i] === "\\") i++;
                    i++;
                }
                if (i < text.length) i++;
                out += `${RESET}\x1b[32m${text.slice(0, i)}${RESET}`;
                text = text.slice(i);
                break;
            }
            case "/": {
                prevKeyword = undefined;
                let i = 1;
                if (text[1] === "/") {
                    while (i < text.length && text[i] !== "\n") i++;
                    const comment = text.slice(0, i);
                    if (text[i] === "\n") i++;
                    if (text[i] === "\r") i++;
                    out += `${RESET}\x1b[2m${comment}${RESET}`;
                    text = text.slice(i);
                    continue;
                }
                if (text[1] === "*") {
                    i = 2;
                    while (i + 2 < text.length && text.slice(i, i + 2) !== "*/") i++;
                    if (i + 2 < text.length && text.slice(i, i + 2) === "*/") {
                        i += 2;
                        out += `${RESET}\x1b[2m${text.slice(0, i)}${RESET}`;
                        text = text.slice(i);
                        continue;
                    }
                    i = 1;
                }
                out += text.slice(0, i);
                text = text.slice(i);
                break;
            }
            case "{":
            case "}":
                if (prevKeyword !== "import") prevKeyword = undefined;
                out += first;
                text = text.slice(1);
                break;
            case "[":
            case "]":
                prevKeyword = undefined;
                out += first;
                text = text.slice(1);
                break;
            case ";":
                prevKeyword = undefined;
                out += `${RESET}\x1b[2m;${RESET}`;
                text = text.slice(1);
                break;
            case ".": {
                prevKeyword = undefined;
                if (text.length > 1 && (IDENTIFIER_START.test(text[1]) || text[1] === "#")) {
                    let i = 2;
                    while (i < text.length && IDENTIFIER_CONTINUE.test(text[i])) i++;
                    if (text[i] === "(") {
                        out += `${RESET}\x1b[3m\x1b[1m${text.slice(0, i)}${RESET}`;
                        text = text.slice(i);
                        continue;
                    }
                }
                out += first;
                text = text.slice(1);
                break;
            }
            case "<":
                prevKeyword = undefined;
                out += `${RESET}<${RESET}`;
                text = text.slice(1);
                break;
            default:
                out += first;
                text = text.slice(1);
                break;
        }
    }
    return out;
}

/** One frame of an `Error.stack`. Line and column are 1-based; 0 when unknown. */
export interface StackFrame {
    /** The function name; empty for an anonymous function. */
    readonly name: string;
    /** Whether the frame is a function (has a name position in the stack text). */
    readonly isFunction: boolean;
    readonly isAsync: boolean;
    readonly isConstructor: boolean;
    readonly file: string;
    readonly line: number;
    readonly column: number;
}

const FRAME_WITH_NAME = /^\s*at (.*?) \((.*?)(?::(\d+))?(?::(\d+))?\)\s*$/;
const FRAME_WITHOUT_NAME = /^\s*at (.*?)(?::(\d+))?(?::(\d+))?\s*$/;

/** The frames of a V8-format stack (`    at name (file:line:column)` / `    at file:line:column`). */
export function parseStack(stack: string): StackFrame[] {
    const frames: StackFrame[] = [];
    for (const text of stack.split("\n")) {
        if (!/^\s*at /.test(text)) continue;
        const named = FRAME_WITH_NAME.exec(text);
        if (named !== null) {
            let name = named[1];
            const isAsync = name.startsWith("async ");
            if (isAsync) name = name.slice(6);
            const isConstructor = name.startsWith("new ");
            if (isConstructor) name = name.slice(4);
            frames.push({
                name: name === "<anonymous>" ? "" : name,
                isFunction: true,
                isAsync,
                isConstructor,
                file: named[2],
                line: named[3] === undefined ? 0 : Number(named[3]),
                column: named[4] === undefined ? 0 : Number(named[4]),
            });
            continue;
        }
        const bare = FRAME_WITHOUT_NAME.exec(text) as RegExpExecArray;
        frames.push({
            name: "",
            isFunction: false,
            isAsync: false,
            isConstructor: false,
            file: bare[1],
            line: bare[2] === undefined ? 0 : Number(bare[2]),
            column: bare[3] === undefined ? 0 : Number(bare[3]),
        });
    }
    return frames;
}

/** Frames of x2's own bundled modules, which Bun implements natively and never shows. */
function isHiddenFrame(frame: StackFrame): boolean {
    return frame.file.startsWith("internal:") || frame.file.startsWith("bun:");
}

/** Frames Bun does not take source lines from (`bun:`/`node:` builtins, unknown sources). */
function isBuiltinFrame(frame: StackFrame): boolean {
    const file = frame.file;
    return (
        file.startsWith("bun:") ||
        file.startsWith("node:") ||
        file.startsWith("internal:") ||
        file === "" ||
        file === "native" ||
        file === "unknown" ||
        file === "[unknown]" ||
        file.startsWith("[source:")
    );
}

/** Bun's `SOURCE_LINES_COUNT`: the throwing line and up to five lines before it. */
const SOURCE_LINES = 6;
const MAX_LINE_LENGTH_WITH_DIVOT = 512;
const MAX_LINE_LENGTH = 1024;

const sourceCache = new Map<string, string[] | null>();

function sourceLines(file: string): string[] | null {
    let lines = sourceCache.get(file);
    if (lines === undefined) {
        try {
            lines = readFileSync(file, "utf8").split("\n");
        } catch {
            lines = null;
        }
        sourceCache.set(file, lines);
    }
    return lines;
}

/** Forgets cached sources (a test may rewrite its own file, e.g. inline snapshots). */
export function clearSourceCache(): void {
    sourceCache.clear();
}

function nameFormatter(frame: StackFrame, colors: boolean): string {
    if (!frame.isFunction) return "";
    if (frame.isConstructor) return `new ${frame.name}`;
    if (frame.name !== "") {
        const name = frame.isAsync ? `async ${frame.name}` : frame.name;
        return colors ? prettyFmt(`<r><b><i>${name}<r>`, true) : name;
    }
    const name = frame.isAsync ? "async <anonymous>" : "<anonymous>";
    return colors ? `${prettyFmt("<r><d>", true)}${name}${prettyFmt("<r>", true)}` : name;
}

/** `SourceURLFormatter`: colored, a file under the run's directory has that directory dimmed. */
function sourceUrlFormatter(frame: StackFrame, colors: boolean): string {
    let out = colors ? prettyFmt("<r><cyan>", true) : "";
    const root = colors && frame.file.startsWith("/") ? process.cwd() : "/";
    if (root.length > 1 && frame.file.startsWith(`${root}/`)) {
        out += `${prettyFmt("<d>", true)}${root}/${prettyFmt("<r><cyan>", true)}${frame.file.slice(root.length + 1)}`;
    } else {
        out += frame.file;
    }
    if (frame.file !== "" && frame.line > 0) out += colors ? prettyFmt("<r><d>:", true) : ":";
    if (colors) out += prettyFmt("<r>", true);
    if (frame.line > 0 && frame.column > 0) {
        out += colors
            ? prettyFmt(`<yellow>${frame.line}<r><d>:<yellow>${frame.column}<r>`, true)
            : `${frame.line}:${frame.column}`;
    } else if (frame.line > 0) {
        out += colors ? prettyFmt(`<yellow>${frame.line}<r>`, true) : String(frame.line);
    }
    return out;
}

/** `print_stack_trace`. */
export function formatStackTrace(frames: readonly StackFrame[], colors: boolean): string {
    let out = "";
    const at = prettyFmt("<r>      <d>at <r>", colors);
    for (const frame of frames) {
        const name = nameFormatter(frame, colors);
        const valid = frame.line > 0;
        if (frame.file === "" && name === "") continue;
        if (name !== "" && valid) {
            out += `${at}${name}${prettyFmt("<d> (<r>", colors)}${sourceUrlFormatter(frame, colors)}${prettyFmt("<d>)<r>", colors)}\n`;
        } else if (valid) {
            out += `${at}${sourceUrlFormatter(frame, colors)}\n`;
        } else if (name !== "") {
            out += `${at}${name}${prettyFmt("<d>", colors)}\n`;
        } else {
            out += `${at}${sourceUrlFormatter(frame, colors)}${prettyFmt("<d>", colors)}\n`;
        }
    }
    return out;
}

function errorDisplayName(name: string, colors: boolean, colon: boolean): string {
    let out = colors ? prettyFmt("<r><red>", true) : "";
    out += name === "" ? "error" : name;
    if (!colon) return colors ? out + prettyFmt("<r>", true) : out;
    return out + (colors ? prettyFmt("<r><d>:<r> ", true) : ": ");
}

/** `print_error_name_and_message`. */
function nameAndMessage(name: string, message: string, code: string | undefined, colors: boolean): string {
    if (name !== "" && message !== "") {
        let displayName = name;
        let displayMessage = message;
        if (name === "Error") {
            displayName = "";
            if (
                code !== undefined &&
                /^[\x00-\x7f]*$/.test(code) &&
                message.length > code.length + 3 &&
                message.startsWith(code) &&
                message[code.length] === ":" &&
                message[code.length + 1] === " "
            ) {
                displayName = code;
                displayMessage = message.slice(code.length + 2);
            }
        }
        return `${errorDisplayName(displayName, colors, true)}${prettyFmt("<b>", colors)}${displayMessage}${prettyFmt("<r>", colors)}\n`;
    }
    if (name !== "") return `${errorDisplayName(name, colors, true)}\n`;
    if (message !== "") {
        return `${errorDisplayName("", colors, true)}${prettyFmt("<b>", colors)}${message}${prettyFmt("<r>", colors)}\n`;
    }
    return `${errorDisplayName("", colors, false)}\n`;
}

function digitCount(n: number): number {
    return String(Math.max(0, n)).length;
}

/** What Bun's `to_zig_exception` reads from a thrown value: name, message, `code`, the stack
 * text, and for an error-like object its `sourceURL`/`line`/`column` frame. */
interface Thrown {
    name: string;
    message: string;
    code: string | undefined;
    stack: string;
    frame: StackFrame | undefined;
}

/** A property read that a throwing getter turns into `undefined`. */
function safeGet(value: Dynamic, key: string): Dynamic {
    try {
        return value[key];
    } catch {
        return undefined;
    }
}

/** A property as text: "" when it is `undefined` or `null`, or when reading or converting it
 * throws. */
function safeText(value: Dynamic, key: string): string {
    try {
        const field = value[key];
        return field === undefined || field === null ? "" : String(field);
    } catch {
        return "";
    }
}

function describeThrown(value: Dynamic): Thrown {
    if (value instanceof Error) {
        const stack = safeGet(value, "stack");
        let code: string | undefined;
        try {
            const own = Object.getOwnPropertyDescriptor(value, "code");
            if (own !== undefined && "value" in own && typeof own.value === "string") code = own.value;
        } catch {}
        return {
            name: safeText(value, "name"),
            message: safeText(value, "message"),
            code,
            stack: typeof stack === "string" ? stack : "",
            frame: undefined,
        };
    }
    if (value !== null && typeof value === "object") {
        const name = safeGet(value, "name");
        const message = safeGet(value, "message");
        const sourceURL = safeGet(value, "sourceURL");
        const line = safeGet(value, "line");
        const column = safeGet(value, "column");
        const frame: StackFrame | undefined =
            typeof sourceURL === "string"
                ? {
                      name: "",
                      isFunction: false,
                      isAsync: false,
                      isConstructor: false,
                      file: sourceURL,
                      line: typeof line === "number" ? line : 0,
                      column: typeof column === "number" ? column : 0,
                  }
                : undefined;
        return {
            name: typeof name === "string" ? name : "",
            message: typeof message === "string" ? message : "",
            code: undefined,
            stack: "",
            frame,
        };
    }
    if (typeof value === "string" || typeof value === "number" || typeof value === "boolean" || typeof value === "bigint") {
        return { name: "", message: String(value), code: undefined, stack: "", frame: undefined };
    }
    return { name: "", message: "", code: undefined, stack: "", frame: undefined };
}

/**
 * The text `bun test` prints for a thrown `value`: up to six source lines ending at the top
 * user frame with a caret under its column, `name: message`, and the stack. Frames of files
 * under `hiddenRoot` (x2's library sources when they load from disk) are hidden like the
 * `internal:`/`bun:` modules, which Bun implements natively.
 */
export function formatError(value: Dynamic, colors: boolean, options: FormatErrorOptions = {}): string {
    return formatErrorInner(value, colors, options, new Set());
}

/** How [`formatError`] prints. */
export interface FormatErrorOptions {
    /** Root of x2's library sources when they load from disk; their frames are hidden. */
    readonly hiddenRoot?: string;
    /**
     * Formats an own property value of an error (Bun's console formatter with its
     * error-property settings). When given, own properties, `code` and nested errors
     * (`cause`, error-valued properties) are printed as `print_errorlike_object` does;
     * `bun test`'s failure printer omits them.
     */
    readonly inspectProperty?: (value: unknown) => string;
    /**
     * Formats a thrown value that is not an `Error` (Bun's console formatter, as `console.log`
     * prints it); when given, the value is printed after its message line, as Bun does for
     * everything but a test callback's synchronous throw.
     */
    readonly dumpValue?: (value: unknown) => string;
    /**
     * Under GitHub Actions (`GITHUB_ACTIONS`, not an AI agent): the workspace directory
     * (`GITHUB_WORKSPACE`, else the run's directory). When given, each printed error is followed
     * by its `::error` workflow command, as Bun's `print_github_annotation` writes it.
     */
    readonly githubWorkspace?: string;
}

/** `github_action_property`: a workflow-command property value (`%`, CR, LF, `:`, `,` escaped,
 * ANSI color sequences dropped). */
function githubProperty(text: string): string {
    // biome-ignore lint/suspicious/noControlCharactersInRegex: ANSI escape sequences
    return text.replace(/\x1b\[[^m]{0,3}m?|[%\r\n:,]/g, c =>
        c.startsWith("\x1b") ? "" : ({ "%": "%25", "\r": "%0D", "\n": "%0A", ":": "%3A", ",": "%2C" })[c] as string,
    );
}

/** `github_action`: a workflow-command message (newlines as `%0A`, a lone CR and ANSI color
 * sequences dropped). */
function githubMessage(text: string): string {
    // biome-ignore lint/suspicious/noControlCharactersInRegex: ANSI escape sequences
    return text.replace(/\r\n|\n|\r|\x1b\[[^m]{0,3}m?/g, c => (c === "\n" || c === "\r\n" ? "%0A" : ""));
}

/** `print_github_annotation`. */
function githubAnnotation(thrown: Thrown, frames: readonly StackFrame[], workspace: string): string {
    const relativeUrl = (file: string) => (file.startsWith("/") ? relative(workspace, file) : file);
    const top = frames[0];
    let out =
        top !== undefined && top.line > 0
            ? `\n::error file=${githubProperty(relativeUrl(top.file))},line=${top.line},col=${top.column},title=`
            : "\n::error title=";
    out += thrown.name === "" || thrown.name === "Error" ? "error" : githubProperty(thrown.name);
    const message = thrown.message;
    if (message !== "") {
        const newline = message.indexOf("\n");
        let cursor = 0;
        if (newline >= 0) {
            cursor = newline + 1;
            out += `: ${githubProperty(message.slice(0, newline))}::`;
        } else {
            out += `: ${githubProperty(message)}::`;
        }
        const next = message.indexOf("\n", cursor);
        if (next >= 0) cursor = next + 1;
        if (cursor > 0) out += githubMessage(message.slice(cursor));
    } else {
        out += "::";
    }
    for (const frame of frames) {
        const name = nameFormatter(frame, false);
        if (frame.file === "" && name === "") continue;
        // Bun hands the relative path to the formatter as its root, which only a dev-server
        // origin uses: frames name the full source URL.
        const location = sourceUrlFormatter(frame, false);
        out += name !== "" ? `%0A      at ${githubMessage(name)} (${githubMessage(location)})` : `%0A      at ${githubMessage(location)}`;
    }
    return `${out}\n`;
}

function formatErrorInner(value: Dynamic, colors: boolean, options: FormatErrorOptions, visited: Set<unknown>): string {
    const hiddenRoot = options.hiddenRoot;
    visited.add(value);
    const thrown = describeThrown(value);
    const parsed = thrown.frame !== undefined ? [thrown.frame] : parseStack(thrown.stack);
    const frames = parsed.filter(
        frame => !isHiddenFrame(frame) && (hiddenRoot === undefined || !frame.file.startsWith(hiddenRoot)),
    );
    let out = "";
    const top = frames.find(frame => !isBuiltinFrame(frame));
    const lines = top !== undefined && top.line > 0 ? sourceLines(top.file) : null;
    if (top !== undefined && lines !== null && top.line <= lines.length) {
        const last = top.line - 1;
        const first = Math.max(0, last - (SOURCE_LINES - 1));
        const pad = digitCount(top.line);
        for (let index = first; index <= last; index++) {
            const display = index + 1;
            const text = lines[index].replace(/[\s]+$/, "");
            const clamped = text.slice(0, MAX_LINE_LENGTH);
            const highlighted = highlightJavaScript(clamped, colors);
            const prefix = " ".repeat(pad - digitCount(display));
            const truncated = clamped.length !== text.length;
            if (index < last) {
                out += prefix;
                out +=
                    truncated && colors
                        ? `${prettyFmt(`<r><b>${display} |<r> `, colors)}${highlighted}${prettyFmt("<r><d> | ... truncated <r>", colors)}\n`
                        : `${prettyFmt(`<r><b>${display} |<r> `, colors)}${highlighted}\n`;
                continue;
            }
            if (lines[index].length === 0) break;
            out += prefix;
            if (truncated) {
                out += colors
                    ? `${prettyFmt(`<r><b>${display} |<r> `, colors)}${highlighted}${prettyFmt("<r><d> | ... truncated <r>", colors)}\n\n`
                    : `${prettyFmt(`<r><b>${display} |<r> `, colors)}${highlighted}\n\n`;
            } else {
                out += `${prettyFmt(`<r><b>${display} |<r> `, colors)}${highlighted}\n`;
                const column = Math.max(0, top.column - 1);
                if (clamped.length < MAX_LINE_LENGTH_WITH_DIVOT || column > MAX_LINE_LENGTH_WITH_DIVOT) {
                    out += " ".repeat(pad + 3 + column);
                    out += prettyFmt("<red><b>^<r>\n", colors);
                } else {
                    out += "\n";
                }
            }
        }
    }
    out += nameAndMessage(thrown.name, thrown.message, thrown.code, colors);
    const nested: Dynamic[] = [];
    if (options.inspectProperty !== undefined && value instanceof Error) {
        out += errorProperties(value, thrown.code, colors, options.inspectProperty, visited, nested);
    } else if (options.dumpValue !== undefined && !(value instanceof Error) && typeof value !== "function") {
        out += `${options.dumpValue(value)}\n`;
    }
    out += formatStackTrace(frames, colors);
    for (const error of nested) out += `\n${formatErrorInner(error, colors, options, visited)}`;
    if (options.githubWorkspace !== undefined) out += githubAnnotation(thrown, frames, options.githubWorkspace);
    return out;
}

/** The own-property block of `print_error_instance_body`: `name: value,` lines padded to the
 * longest printed (enumerable) name (at most 10), then ` code: "…"`; error-valued properties and `cause` are
 * collected into `nested`, printed after the stack. */
function errorProperties(
    error: Dynamic,
    code: string | undefined,
    colors: boolean,
    inspect: (value: unknown) => string,
    visited: Set<unknown>,
    nested: Dynamic[],
): string {
    const fields = Reflect.ownKeys(error).filter(
        key =>
            (typeof key === "symbol" || !/^(0|[1-9]\d*)$/.test(key)) &&
            key !== "message" &&
            key !== "name" &&
            key !== "stack" &&
            !(key === "code" && code !== undefined) &&
            Object.getOwnPropertyDescriptor(error, key)?.enumerable !== false,
    );
    const longest = Math.min(10, Math.max(0, ...fields.map(key => String(key).length)));
    let out = "";
    let first = true;
    let sawCause = false;
    for (const key of fields) {
        const descriptor = Object.getOwnPropertyDescriptor(error, key);
        if (descriptor === undefined || !("value" in descriptor)) continue;
        const value = descriptor.value;
        const circular = value instanceof Error && (value === error || visited.has(value));
        if (value instanceof Error && !circular) {
            if (key === "cause") sawCause = true;
            nested.push(value);
            continue;
        }
        if (circular && key === "cause") sawCause = true;
        const name = String(key);
        first = false;
        out += " ".repeat(Math.max(0, longest - name.length));
        out += prettyFmt(` ${name}<r><d>:<r> `, colors);
        out += inspect(value);
        out += prettyFmt("<r><d>,<r>\n", colors);
    }
    if (code !== undefined) {
        first = false;
        out += " ".repeat(Math.max(0, longest - 4));
        out += prettyFmt(` code<r><d>:<r> <green>${JSON.stringify(code)}<r>\n`, colors);
    }
    if (!sawCause && Object.hasOwn(error, "cause")) {
        const cause = error.cause;
        if (cause instanceof Error) {
            if (cause === error || visited.has(cause)) {
                first = false;
                out += " ".repeat(Math.max(0, longest - 5));
                out += prettyFmt(" cause<r><d>:<r> <r><cyan>[Circular]<r><r><d>,<r>\n", colors);
            } else {
                nested.push(cause);
            }
        }
    }
    if (!first) out += "\n";
    return out;
}
