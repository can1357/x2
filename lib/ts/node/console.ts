// Bun's global console and its Node-compatible, stream-bound Console are distinct printers.
import { codedError, invalidArgType, invalidArgValue } from "internal:errors";
import { formatWithOptions, getStringWidth, inspect } from "internal:util/inspect";
import { validateInteger } from "internal:validators";
import process from "node:process";
import { isMap, isMapIterator, isSet, isSetIterator } from "node:util/types";

// biome-ignore lint/suspicious/noExplicitAny: stream, options and table data are supplied by the caller.
type Dynamic = any;

function renderTable(headers: string[], columns: string[][]): string {
	const widths = headers.map((name, i) => {
		let width = getStringWidth(name);
		const col = columns[i];
		for (let j = 0; j < col.length; j++) if (col[j] !== undefined) width = Math.max(width, getStringWidth(col[j]));
		return width;
	});
	const bars = widths.map(width => "─".repeat(width + 2));
	function row(index: number): string {
		let result = "│";
		for (let i = 0; i < headers.length; i++) {
			const cell = index < 0 ? headers[i] : columns[i][index] ?? "";
			const pad = widths[i] - getStringWidth(cell);
			result += ` ${" ".repeat(Math.floor(pad / 2))}${cell}${" ".repeat(Math.ceil(pad / 2))} │`;
		}
		return result;
	}
	const lines = [`┌${bars.join("┬")}┐`, row(-1), `├${bars.join("┼")}┤`];
	for (let i = 0; i < columns[0].length; i++) lines.push(row(i));
	lines.push(`└${bars.join("┴")}┘`);
	return lines.join("\n");
}

// A handled write failure must not turn into an unhandled stream 'error' event.
function ignoreWriteError(): void {}

function errorHandler(stream: Dynamic) {
	return (error: Dynamic) => {
		if (error && stream.listenerCount("error") === 0) stream.once("error", ignoreWriteError);
	};
}

function writeLine(target: Dynamic, stream: Dynamic, text: string): void {
	const indent = target._indent;
	if (indent) text = indent + text.replaceAll("\n", `\n${indent}`);
	if (!target._ignoreErrors) {
		stream.write(`${text}\n`);
		return;
	}
	// Writable may emit an error during write or after its callback; leave user listeners intact.
	const temporary = stream.listenerCount("error") === 0;
	if (temporary) stream.once("error", ignoreWriteError);
	try {
		stream.write(`${text}\n`, stream === target._stdout ? target._stdoutErrorHandler : target._stderrErrorHandler);
	} catch (error) {
		if (error instanceof RangeError && error.message.includes("call stack")) throw error;
	} finally {
		if (temporary) stream.removeListener("error", ignoreWriteError);
	}
}

function optionsFor(target: Dynamic, stream: Dynamic): Dynamic {
	const opts = target._inspectOptions;
	if (opts?.colors !== undefined) return opts;
	const colors = target._colorMode === "auto" ? !!stream.isTTY && (!stream.getColorDepth || stream.getColorDepth() > 2) : target._colorMode;
	return { ...opts, colors };
}

function elapsed(ms: number): string {
	if (ms < 1000) return `${Number(ms.toFixed(3))}ms`;
	if (ms < 60000) return `${(ms / 1000).toFixed(3)}s`;
	const seconds = ((ms % 60000) / 1000).toFixed(3).padStart(6, "0");
	const minutes = Math.floor(ms / 60000);
	return minutes < 60 ? `${minutes}:${seconds} (m:ss.mmm)` : `${Math.floor(minutes / 60)}:${String(minutes % 60).padStart(2, "0")}:${seconds} (h:mm:ss.mmm)`;
}

function logTime(target: Dynamic, label: string, method: string, args: Dynamic[]): void {
	const start = target._times.get(label);
	if (start === undefined) {
		process.emitWarning(`No such label '${label}' for console.${method}()`);
		return;
	}
	const diff = process.hrtime(start);
	target.log("%s: %s", label, elapsed(diff[0] * 1000 + diff[1] / 1e6), ...args);
}

const methods = ["log", "warn", "dir", "time", "timeEnd", "timeLog", "trace", "assert", "clear", "count", "countReset", "group", "groupEnd", "table", "debug", "info", "dirxml", "error", "groupCollapsed"];

export class Console {
	_stdout: Dynamic;
	_stderr: Dynamic;
	_stdoutErrorHandler: Dynamic;
	_stderrErrorHandler: Dynamic;
	_ignoreErrors: boolean;
	_inspectOptions: Dynamic;
	_colorMode: Dynamic;
	_groupIndentation: number;
	_indent = "";
	_counts = new Map<string, number>();
	_times = new Map<string, number[]>();

	constructor(stdoutOrOptions?: Dynamic, stderr?: Dynamic, ignoreErrors = true) {
		const opts = stdoutOrOptions && typeof stdoutOrOptions.write === "function" ? { stdout: stdoutOrOptions, stderr, ignoreErrors } : stdoutOrOptions ?? {};
		const stdout = opts.stdout;
		stderr = opts.stderr === undefined ? stdout : opts.stderr;
		if (typeof stdout?.write !== "function") throw codedError("ERR_CONSOLE_WRITABLE_STREAM", "stdout is not a writable stream", TypeError);
		if (typeof stderr?.write !== "function") throw codedError("ERR_CONSOLE_WRITABLE_STREAM", "stderr is not a writable stream", TypeError);
		const mode = opts.colorMode;
		if (mode !== undefined && mode !== "auto" && typeof mode !== "boolean") throw invalidArgValue("colorMode", mode, "must be one of: 'auto', true, false");
		if (opts.inspectOptions !== undefined) {
			if (opts.inspectOptions === null || typeof opts.inspectOptions !== "object") throw invalidArgType("options.inspectOptions", "Object", opts.inspectOptions);
			if (opts.inspectOptions.colors !== undefined && mode !== undefined) throw codedError("ERR_INCOMPATIBLE_OPTION_PAIR", 'Option "options.inspectOptions.color" cannot be used in combination with option "colorMode"', TypeError);
		}
		const indentation = opts.groupIndentation === undefined ? 2 : opts.groupIndentation;
		validateInteger(indentation, "groupIndentation", 0, 1000);
		this._stdout = stdout;
		this._stderr = stderr;
		this._stdoutErrorHandler = errorHandler(stdout);
		this._stderrErrorHandler = errorHandler(stderr);
		this._colorMode = mode ?? "auto";
		this._inspectOptions = opts.inspectOptions;
		this._groupIndentation = indentation;
		this._ignoreErrors = opts.ignoreErrors === undefined ? true : !!opts.ignoreErrors;
		for (const key of methods) (this as Dynamic)[key] = (this as Dynamic)[key].bind(this);
	}

	log(...args: Dynamic[]): void { writeLine(this, this._stdout, formatWithOptions(optionsFor(this, this._stdout), ...args)); }
	warn(...args: Dynamic[]): void { writeLine(this, this._stderr, formatWithOptions(optionsFor(this, this._stderr), ...args)); }
	dir(obj: unknown, options?: Dynamic): void { writeLine(this, this._stdout, inspect(obj, { customInspect: false, ...optionsFor(this, this._stdout), ...options })); }
	assert(expression: unknown, ...args: Dynamic[]): void {
		if (expression) return;
		if (args.length) args[0] = `Assertion failed: ${args[0]}`;
		else args.push("Assertion failed");
		this.warn(...args);
	}
	trace(...args: Dynamic[]): void {
		// Bun formats trace arguments for their inspection side effects, but prints the captured Error stack.
		formatWithOptions(optionsFor(this, this._stderr), ...args);
		const err: Dynamic = new Error();
		(Error as Dynamic).captureStackTrace(err, Console.prototype.trace);
		this.error(err.stack);
	}
	clear(): void {
		if (this._stdout.isTTY && process.env.TERM !== "dumb") {
			this._stdout.write("\u001b[1;1H");
			this._stdout.write("\u001b[0J");
		}
	}
	count(label = "default"): void {
		label = String(label);
		const count = (this._counts.get(label) ?? 0) + 1;
		this._counts.set(label, count);
		this.log(`${label}: ${count}`);
	}
	countReset(label = "default"): void {
		label = String(label);
		if (!this._counts.delete(label)) process.emitWarning(`Count for '${label}' does not exist`);
	}
	time(label = "default"): void {
		label = String(label);
		if (this._times.has(label)) process.emitWarning(`Label '${label}' already exists for console.time()`);
		else this._times.set(label, process.hrtime());
	}
	timeEnd(label = "default"): void {
		label = String(label);
		logTime(this, label, "timeEnd", []);
		this._times.delete(label);
	}
	timeLog(label = "default", ...args: Dynamic[]): void { logTime(this, String(label), "timeLog", args); }
	group(...args: Dynamic[]): void {
		if (args.length) this.log(...args);
		this._indent += " ".repeat(this._groupIndentation);
	}
	groupEnd(): void { this._indent = this._indent.slice(this._groupIndentation); }
	table(data: Dynamic, properties?: string[]): void {
		if (properties !== undefined && !Array.isArray(properties)) throw invalidArgType("properties", "Array", properties);
		if (data === null || typeof data !== "object") return this.log(data);
		const opts = optionsFor(this, this._stdout);
		const cell = (v: Dynamic) => inspect(v, { depth: v !== null && typeof v === "object" && !Array.isArray(v) && Object.keys(v).length > 2 ? -1 : 0, maxArrayLength: 3, breakLength: Infinity, ...opts });
		const map = isMap(data);
		if (map || isSet(data) || isMapIterator(data) || isSetIterator(data)) {
			const indices: string[] = [], keys: string[] = [], values: string[] = [];
			for (const item of data) {
				indices.push(cell(indices.length));
				if (map) keys.push(cell(item[0]));
				values.push(cell(map ? item[1] : item));
			}
			this.log(map ? renderTable(["(iteration index)", "Key", "Values"], [indices, keys, values]) : renderTable(["(iteration index)", "Values"], [indices, values]));
			return;
		}
		const index = Object.keys(data);
		const columns: Record<string, string[]> = Object.create(null);
		const primitives: string[] = [];
		for (let i = 0; i < index.length; i++) {
			const item = data[index[i]];
			const primitive = item === null || (typeof item !== "object" && typeof item !== "function");
			if (properties === undefined && primitive) primitives[i] = cell(item);
			else for (const key of properties ?? Object.keys(item)) {
				if (!Object.hasOwn(columns, key)) columns[key] = [];
				columns[key][i] = !primitive && Object.hasOwn(item, key) ? cell(item[key]) : "";
			}
		}
		const headers = Object.keys(columns);
		const cells = headers.map(key => columns[key]);
		if (primitives.length) { headers.push("Values"); cells.push(primitives); }
		headers.unshift("(index)");
		cells.unshift(index);
		this.log(renderTable(headers, cells));
	}
}

export interface Console {
	debug: Console["log"];
	info: Console["log"];
	dirxml: Console["log"];
	error: Console["warn"];
	groupCollapsed: Console["group"];
}
Console.prototype.debug = Console.prototype.log;
Console.prototype.info = Console.prototype.log;
Console.prototype.dirxml = Console.prototype.log;
Console.prototype.error = Console.prototype.warn;
Console.prototype.groupCollapsed = Console.prototype.group;

const globalConsole: Dynamic = console;
globalConsole.Console = Console;
export const { log, info, debug, warn, error, dir, trace, assert, table } = globalConsole;
export default globalConsole;
