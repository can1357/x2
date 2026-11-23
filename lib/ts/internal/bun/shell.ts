// Bun's shell tag. The host shell supplies process groups, pipes and redirections;
// it never parses an interpolated value. Values travel to the shell as separate
// argv entries. Only literal template text and explicit {raw: ...} enter the lexer.
import { Buffer } from "node:buffer";
import { spawn } from "internal:bun/spawn";

type Env = Record<string, unknown>;
const marker = "\x00";

function checked(text: string): string {
	if (text.includes(marker)) throw new TypeError(`The shell argument must be a string without null bytes. Received "${text}"`);
	return text;
}

function interpolate(value: unknown, argv: string[]): string {
	if (Array.isArray(value)) return value.map(item => interpolate(item, argv)).join(" ");
	if (value !== null && typeof value === "object") {
		const obj = value as { raw?: unknown; toString?: () => string };
		if (obj.raw !== undefined) return checked(String(obj.raw));
		if (ArrayBuffer.isView(obj) || obj instanceof ArrayBuffer) throw new Error('expected a command or assignment but got: "JSObjRef"');
		if (typeof obj.toString !== "function") throw new Error("Invalid JS object used in shell: ");
		if (obj.toString === Object.prototype.toString) throw new Error(`Invalid JS object used in shell: ${String(value)}, you might need to call \`.toString()\` on it`);
	}
	if (typeof value === "symbol") throw new TypeError("Cannot convert a symbol to a string");
	argv.push(checked(String(value)));
	return marker;
}

// Do not let interpolation select a host-shell-only builtin such as `eval` or
// `source`. `exec` searches for an external executable, never a function/builtin.
// Run it in a subshell so cd, sequences and pipeline exit status compose normally.
const dispatch = `__x2_cmd() {
  case "$1" in
    '') return 0;;
    cd|pwd|echo|true|false|exit) local op=$1; shift; builtin "$op" "$@";;
    export) shift; if [ $# = 0 ]; then /usr/bin/env; else local pair; for pair in "$@"; do
      [[ $pair =~ ^[a-zA-Z_][a-zA-Z0-9_]*(=|$) ]] || return 1
      builtin export -- "$pair" || return 1
    done; fi;;
    *) if type -P -- "$1" >/dev/null; then (exec -- "$@"); else printf 'bun: command not found: %s\\n' "$1" >&2; return 1; fi;;
  esac
}
`;

const safeText = /^[a-zA-Z0-9_./:@%+!^-]+/;
const varName = /^[a-zA-Z_][a-zA-Z_0-9]*/;
const assignment = /^[a-zA-Z_][a-zA-Z_0-9]*=/;
const redirect = /^(?:[012]?(?:>>|>&[012]|<&[012]|<|>)|&>>?)/;
function quote(text: string): string { return "'" + text.replaceAll("'", "'\\''") + "'"; }

class Compiler {
	private pos = 0;
	private nextArg = 0;
	constructor(private readonly src: string) {}

	// A command list, optionally inside a command substitution or subshell.
	list(end = ""): string {
		let out = "", needCommand = true, needFile = false, after = "";
		while (this.pos < this.src.length) {
			const rest = this.src.slice(this.pos), ch = rest[0];
			if (ch === " " || ch === "\t" || ch === "\r") { this.pos++; continue; }
			if (ch === "#") {
				const newline = rest.indexOf("\n");
				const comment = newline < 0 ? rest : rest.slice(0, newline);
				for (let i = 0; i < comment.length; i++) if (comment[i] === marker) this.nextArg++;
				this.pos += comment.length;
				continue;
			}
			if (end && ch === end) { this.pos++; break; }
			if (ch === "(" && needCommand && !needFile) {
				this.pos++;
				out += " (" + this.list(")") + ")";
				needCommand = false;
				after = "";
				continue;
			}
			if (ch === "(" || ch === ")") throw new Error("Unexpected token: `" + ch + "`");
			if (rest.startsWith("<<")) throw new Error("Unsupported shell redirection: <<");
			const redir = redirect.exec(rest);
			if (redir) {
				if (needFile) throw new Error("Redirection with no file");
				this.pos += redir[0].length;
				out += " " + redir[0];
				needFile = !/[012]$/.test(redir[0]);
				continue;
			}
			if (ch === "&" || ch === "|" || ch === ";" || ch === "\n") {
				if (needFile) throw new Error("Redirection with no file");
				const op = (ch === "&" || ch === "|") && rest[1] === ch ? ch + ch : ch;
				if (op === "&") throw new Error('Background commands "&" are not supported yet.');
				this.pos += op.length;
				if (needCommand && (op === "\n" || op === ";") && (!out || after)) continue;
				out += op === ";" || op === "\n" ? "\n" : " " + op;
				needCommand = true;
				after = op;
				continue;
			}
			const assign = needCommand && !needFile ? assignment.exec(rest) : null;
			if (assign) this.pos += assign[0].length;
			if (needCommand && !needFile && !assign) { out += " __x2_cmd"; needCommand = false; }
			out += " " + (assign ? assign[0] : "") + this.word(end);
			needFile = false;
			after = "";
		}
		if (needFile) throw new Error("Redirection with no file");
		if (after === "|") throw new Error("Unexpected EOF");
		if (after === "&&" || after === "||") throw new Error("expected a command or assignment");
		return out;
	}

	// Translate a Bun word to a Bash word. Re-quote data even in single/double
	// quotes: these are Bun quote contexts, not quotes across generated shell code.
	private word(end: string): string {
		let out = "", q = "";
		while (this.pos < this.src.length) {
			const ch = this.src[this.pos];
			if (!q && (/[ \t\r\n;&|<>()]/.test(ch) || (end === "`" && ch === end))) break;
			this.pos++;
			if (ch === marker) { out += '"${' + (++this.nextArg) + '}"'; continue; }
			if (q && ch === q) { q = ""; continue; }
			if (!q && (ch === "'" || ch === '"')) {
				q = ch;
				if (this.src[this.pos] === q) out += "''";
				continue;
			}
			if (ch === "\\" && q !== "'") {
				const next = this.src[this.pos];
				if (next === undefined) break;
				if (next === marker) continue;
				if (!q || '$`"\\\n'.includes(next)) {
					if (next === "\n" && !q) break;
					this.pos++;
					if (next !== "\n") out += quote(next);
					continue;
				}
			}
			if (q !== "'" && (ch === "`" || ch === "$" && this.src[this.pos] === "(")) {
				if (ch === "$") this.pos++;
				const sub = "$(" + this.list(ch === "$" ? ")" : "`") + ")";
				out += q ? '"' + sub + '"' : sub;
				continue;
			}
			if (q !== "'" && ch === "$") {
				const rest = this.src.slice(this.pos), name = varName.exec(rest);
				if (name) {
					this.pos += name[0].length;
					out += '${' + name[0] + ':+"$' + name[0] + '"}';
					continue;
				}
				if (/^[0-9]/.test(rest)) {
					out += quote(process.argv[Number(rest[0])] ?? "");
					this.pos++;
					continue;
				}
			}
			if (!q && !out && ch === "~" && this.src[this.pos] === "/") { out += '"$HOME"'; continue; }
			if (!q && "*?[]{},".includes(ch)) { out += ch; continue; }
			const run = safeText.exec(this.src.slice(this.pos - 1));
			if (run) {
				out += quote(run[0]);
				this.pos += run[0].length - 1;
			} else out += quote(ch);
		}
		return out;
	}
}

class ShellOutput {
	constructor(readonly stdout: Buffer, readonly stderr: Buffer, readonly exitCode: number) {}
	text(encoding?: string): string { return this.stdout.toString(encoding); }
	json(): unknown { return JSON.parse(this.text()); }
	bytes(): Uint8Array { return new Uint8Array(this.stdout.buffer, this.stdout.byteOffset, this.stdout.byteLength); }
	arrayBuffer(): ArrayBuffer { return this.stdout.buffer.slice(this.stdout.byteOffset, this.stdout.byteOffset + this.stdout.byteLength); }
	blob(): Blob { return new Blob([this.stdout]); }
}

class ShellError extends Error {
	readonly exitCode: number;
	readonly stdout: Buffer;
	readonly stderr: Buffer;
	constructor(readonly info: ShellOutput) {
		super(`Failed with exit code ${info.exitCode}`);
		this.name = "ShellError";
		this.exitCode = info.exitCode;
		this.stdout = info.stdout;
		this.stderr = info.stderr;
	}
	text(encoding?: string): string { return this.info.text(encoding); }
	json(): unknown { return this.info.json(); }
	bytes(): Uint8Array { return this.info.bytes(); }
	arrayBuffer(): ArrayBuffer { return this.info.arrayBuffer(); }
	blob(): Blob { return this.info.blob(); }
}

async function collect(stream: ReadableStream<Uint8Array>, output?: typeof process.stdout): Promise<Buffer> {
	const chunks: Uint8Array[] = [];
	let length = 0;
	const reader = stream.getReader();
	try {
		while (true) {
			const { value, done } = await reader.read();
			if (done) break;
			if (output) output.write(value);
			chunks.push(value);
			length += value.length;
		}
	} finally { reader.releaseLock(); }
	if (chunks.length === 1) return Buffer.from(chunks[0].buffer, chunks[0].byteOffset, length);
	return Buffer.concat(chunks, length);
}

class ShellPromise extends Promise<ShellOutput> {
	static get [Symbol.species]() { return Promise; }
	private resolveOutput: (out: ShellOutput) => void;
	private rejectOutput: (error: unknown) => void;
	private started = false;
	private silent = false;
	constructor(private argv: string[], private dir?: string, private vars?: Env, private fail = true) {
		let res, rej;
		// x2 constructs derived promises through the subclass even when species is
		// Promise. Hand its capability executor an ordinary Promise in that case.
		if (typeof argv === "function") return new Promise(argv) as ShellPromise;
		super((resolve, reject) => { res = resolve; rej = reject; });
		this.resolveOutput = res!;
		this.rejectOutput = rej!;
	}
	private configure(): void { if (this.started) throw new Error("Shell is already running"); }
	cwd(path?: string): this { this.configure(); this.dir = path === undefined ? undefined : String(path); return this; }
	env(vars?: Env): this { this.configure(); this.vars = readEnv(vars); return this; }
	quiet(): this { this.configure(); this.silent = true; return this; }
	nothrow(): this { this.fail = false; return this; }
	throws(on?: boolean): this { this.fail = Boolean(on); return this; }
	run(): this {
		if (!this.started) {
			this.started = true;
			this.execute().then(this.resolveOutput, this.rejectOutput);
		}
		return this;
	}
	private async execute(): Promise<ShellOutput> {
		const child = spawn(this.argv, { cwd: this.dir, env: this.vars ?? process.env, stdout: "pipe", stderr: "pipe" });
		const [stdout, stderr, code] = await Promise.all([
			collect(child.stdout, this.silent ? undefined : process.stdout),
			collect(child.stderr, this.silent ? undefined : process.stderr),
			child.exited,
		]);
		const out = new ShellOutput(stdout, stderr, code);
		if (code !== 0 && this.fail) throw new ShellError(out);
		return out;
	}
	then<TResult1 = ShellOutput, TResult2 = never>(onOk?: ((value: ShellOutput) => TResult1 | PromiseLike<TResult1>) | null, onErr?: ((reason: unknown) => TResult2 | PromiseLike<TResult2>) | null): Promise<TResult1 | TResult2> {
		this.run();
		return Promise.prototype.then.call(this, onOk, onErr);
	}
	async text(encoding?: string): Promise<string> { return (await this.quiet()).text(encoding); }
	async json(): Promise<unknown> { return (await this.quiet()).json(); }
	async *lines(): AsyncGenerator<string> { yield* (await this.text()).split("\n"); }
	async bytes(): Promise<Uint8Array> { return (await this.quiet()).bytes(); }
	async arrayBuffer(): Promise<ArrayBuffer> { return (await this.quiet()).arrayBuffer(); }
	async blob(): Promise<Blob> { return (await this.quiet()).blob(); }
}

function readEnv(vars: Env | undefined): Env | undefined {
	if (vars === undefined) return undefined;
	if (vars === null || typeof vars !== "object") throw new TypeError("env must be an object");
	return { ...vars };
}

function Shell() {
	let dir: string | undefined, vars: Env | undefined, fail = true;
	function shell(parts: TemplateStringsArray, ...values: unknown[]): ShellPromise {
		if (!Array.isArray(parts?.raw)) throw new Error("Please use '$' as a tagged template function: $`cmd arg1 arg2`");
		const argv: string[] = [];
		let source = checked(parts.raw[0]);
		for (let i = 0; i < values.length; i++) source += interpolate(values[i], argv) + checked(parts.raw[i + 1]);
		const script = new Compiler(source).list();
		return new ShellPromise(["/bin/bash", "--noprofile", "--norc", "-pc", dispatch + script, "bun", ...argv], dir, vars, fail);
	}
	shell.cwd = (path?: string) => {
		if (path !== undefined && typeof path !== "string") throw new TypeError("cwd must be a string or undefined");
		dir = path;
		return shell;
	};
	shell.env = (env?: Env) => { vars = readEnv(env); return shell; };
	shell.nothrow = () => { fail = false; return shell; };
	shell.throws = (on?: boolean) => { fail = Boolean(on); return shell; };
	shell.Shell = Shell;
	shell.ShellPromise = ShellPromise;
	shell.ShellError = ShellError;
	shell.escape = (value: unknown): string => {
		const text = String(value);
		return !text || /[\x08-\x0a\x0d "#$&'()*,;<=>?[\\\]`{|}~0-9]/.test(text) ? '"' + text.replace(/["$`\\]/g, "\\$&") + '"' : text;
	};
	return shell;
}

export const $ = Shell();
export default { $ };
