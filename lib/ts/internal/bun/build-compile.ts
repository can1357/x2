import { readdirSync, readFileSync, statSync } from "node:fs";
import { basename, dirname, extname, join, relative, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import process from "node:process";
import { blobBytesSync, blobInternal } from "internal:blob";
import { writeExecutable } from "internal:standalone";
import { artifact, type BuildArtifact } from "internal:bun/build-artifact";
import type { BuildConfig, Options } from "internal:bun/build";
import { invalidArguments } from "internal:bun/errors";

interface Compile { target?: string; outfile?: string; execArgv?: string[]; assets?: string[] }
function settings(config: BuildConfig): Compile {
	return typeof config.compile === "string" ? { target: config.compile } : typeof config.compile === "object" && config.compile !== null ? config.compile : {};
}
function inputPath(input: string): string { return input.startsWith("file:") ? fileURLToPath(input) : resolve(input); }
function executablePath(config: BuildConfig): string {
	const entry = inputPath(config.entrypoints[0]);
	const stem = basename(entry, extname(entry));
	const name = settings(config).outfile || (stem === "index" ? basename(dirname(entry)) : stem);
	return resolve(config.outdir || ".", name);
}

export function validateCompile(config: BuildConfig): void {
	const raw = config.compile;
	if (raw !== true && typeof raw !== "string" && (typeof raw !== "object" || raw === null || Array.isArray(raw))) throw invalidArguments("Expected a compile target or compile options");
	const opts = settings(config);
	for (const key in opts) if (Object.hasOwn(opts, key) && key !== "target" && key !== "outfile" && key !== "execArgv" && key !== "assets") {
		throw invalidArguments(`Unsupported compile option: ${key}`);
	}
	if (process.platform !== "darwin" && process.platform !== "linux") throw invalidArguments("Standalone compilation requires macOS or Linux");
	if (opts.target !== undefined && opts.target !== `bun-${process.platform}-${process.arch}`) throw invalidArguments(`Cannot compile target ${opts.target} with this runtime (host: bun-${process.platform}-${process.arch})`);
	if (opts.outfile !== undefined && (typeof opts.outfile !== "string" || !opts.outfile || opts.outfile.includes("\0"))) throw invalidArguments("Expected a nonempty compile.outfile");
	if (opts.execArgv !== undefined && (!Array.isArray(opts.execArgv) || !opts.execArgv.every((arg) => typeof arg === "string" && !arg.includes("\0")))) throw invalidArguments("Expected compile.execArgv to be an array of strings without NUL bytes");
	if (opts.assets !== undefined && (!Array.isArray(opts.assets) || !opts.assets.every(path => typeof path === "string" && path.length > 0 && !path.includes("\0")))) throw invalidArguments("Expected compile.assets to be an array of paths");
	for (const arg of opts.execArgv ?? []) {
		if (/^(?:--(?:preload|require|import|cwd|env-file|config|watch|hot|inspect(?:-brk|-wait)?|conditions)|-r)(?:=|$)/.test(arg)) {
			throw invalidArguments(`Standalone runtime does not support compile.execArgv option ${arg}`);
		}
	}
	if (config.splitting || config.entrypoints.length !== 1) throw invalidArguments("Standalone compilation requires one entry point without splitting");
	if (config.bytecode || config.optimize?.bytecode) throw invalidArguments("Standalone bytecode is not supported on this runtime");
	if (config.sourcemap === "linked" || config.sourcemap === "external" || (config.sourcemap === true && config.outdir)) throw invalidArguments("Standalone compilation requires an inline source map");
	if (config.format && config.format !== "esm") throw invalidArguments("Standalone compilation requires esm format");
	const outfile = executablePath(config);
	if (basename(outfile) === "bun" || basename(outfile) === "bunx") throw invalidArguments("Cannot use compile with an output file named 'bun' or 'bunx'");
	if (outfile === inputPath(config.entrypoints[0]) || outfile === process.execPath) throw invalidArguments("Cannot overwrite the entry point or running executable");
}

export function embeddedAssetPath(options: Options, path: string): string {
	const name = relative(resolve(options.outdir || "."), resolve(path));
	if (!name || name === ".." || name.startsWith("../")) throw invalidArguments("Embedded asset must be inside the output directory");
	return `/$bunfs/root/${name}`;
}

export function compileExecutable(options: Options, outputs: BuildArtifact[]): BuildArtifact[] {
	const entry = outputs.find(file => file.kind === "entry-point");
	if (!entry || (entry.loader !== "js" && entry.loader !== "jsx" && entry.loader !== "ts" && entry.loader !== "tsx")) throw invalidArguments("Standalone compilation requires a JavaScript entry point");
	const path = executablePath(options);
	const main = `/$bunfs/root/${basename(path)}`;
	const assets: [string, number][] = [];
	const bytes = [blobBytesSync(blobInternal(entry)!)!];
	const names = new Set([main]);
	const folders = new Set<string>();
	function add(name: string, data: Uint8Array): void {
		if (names.has(name) || folders.has(name)) throw invalidArguments(`Asset collides with another embedded file at ${name}`);
		for (let parent = dirname(name); parent !== "/$bunfs/root" && !folders.has(parent); parent = dirname(parent)) {
			if (names.has(parent)) throw invalidArguments(`Asset directory collides with an embedded file at ${parent}`);
			folders.add(parent);
		}
		names.add(name);
		assets.push([name, data.byteLength]);
		bytes.push(data);
	}
	for (const file of outputs) {
		if (file === entry) continue;
		if (file.kind !== "asset") throw invalidArguments(`Unsupported standalone output kind: ${file.kind}`);
		const name = embeddedAssetPath(options, file.path);
		add(name, blobBytesSync(blobInternal(file)!)!);
	}
	const opts = settings(options);
	for (const source of opts.assets ?? []) {
		const disk = resolve(source);
		const name = `/$bunfs/root/${basename(disk)}`;
		const stat = statSync(disk)!;
		if (stat.isFile()) add(name, readFileSync(disk));
		else if (stat.isDirectory()) {
			const pending = [[disk, name]];
			while (pending.length) {
				const [directory, prefix] = pending.pop()!;
				for (const child of readdirSync(directory, { withFileTypes: true })) {
					const virtual = `${prefix}/${child.name}`;
					const source = join(directory, child.name);
					if (child.isFile()) add(virtual, readFileSync(source));
					else if (child.isDirectory()) pending.push([source, virtual]);
				}
			}
		} else throw invalidArguments(`Cannot embed non-regular asset ${source}`);
	}
	const execArgv = opts.execArgv ?? [];
	writeExecutable(path, main, JSON.stringify({ main: [main, bytes[0].byteLength], execArgv, assets }), bytes, execArgv.join("\0"));
	// Like Bun, the artifact describes the linked JS; the native executable lives at .path.
	return [artifact(bytes[0], entry.type, { path, kind: entry.kind, loader: entry.loader, hash: entry.hash, sourcemap: null })];
}
