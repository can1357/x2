// The factory borrows node:fs's operations only when called: node:fs itself imports this module.
import * as builtins from "py:builtins";
import * as errno from "py:errno";
import { basename, dirname, isAbsolute, join, relative, resolve, sep } from "node:path";
import { codedError, invalidArgType, uvException } from "internal:errors";
import { submit } from "internal:fs";
import { compileGlob, GLOBSTAR, type GlobPattern, matchCompiledGlob } from "internal:fs/glob";
import { nextTick } from "internal:loop";
import { validateBoolean, validateFunction, validateInt32, validateInteger, validateObject, validateString, validateStringArray } from "internal:validators";
import { ObjectGetPrototypeOf } from "internal:primordials";

// biome-ignore lint/suspicious/noExplicitAny: shared node:fs operations accept paths, buffers, options, and callbacks dynamically.
type Dynamic = any;
interface Driver {
	fs(): Dynamic;
	toPath(path: Dynamic, name?: string): string;
	readdirSync(path: string, options: Dynamic): Dynamic[];
	dirent(name: string, mode: number, parent: string): Dynamic;
	pathEncoding(options: Dynamic): string;
	encodedPath(path: string, encoding: string): Dynamic;
}

const withTypes = { withFileTypes: true };

function closedError(): Error {
	return codedError("ERR_DIR_CLOSED", "Directory handle was closed");
}

/** Only the explicitly synchronous methods use readdirSync. Async reads and closes are serialized in call order. */
export class Dir {
	#driver: Driver;
	#path: Dynamic;
	#encoding: string;
	#recursive: boolean;
	#pending: string[];
	#entries: Dynamic[] = [];
	#closed = false;
	#tail: Promise<void> | undefined;

	constructor(driver: Driver, path: Dynamic, root: string, encoding: string, recursive: boolean) {
		this.#driver = driver;
		this.#path = path;
		this.#encoding = encoding;
		this.#recursive = recursive;
		this.#pending = [root];
	}
	get path(): Dynamic { return this.#path; }

	#take(): Dynamic {
		const entry = this.#entries.pop();
		if (this.#recursive && entry.isDirectory()) this.#pending.push(join(entry.parentPath, entry.name));
		if (this.#encoding === "buffer") return this.#driver.encodedPath(entry.name, "buffer");
		if (this.#encoding !== "utf8" && this.#encoding !== "utf-8") {
			entry.name = this.#driver.encodedPath(entry.name, this.#encoding);
			entry.path = entry.parentPath = this.#driver.encodedPath(entry.parentPath, this.#encoding);
		}
		return entry;
	}
	async #read(): Promise<Dynamic> {
		if (this.#closed) throw closedError();
		while (!this.#entries.length) {
			const dir = this.#pending.pop();
			if (dir === undefined) return null;
			this.#entries = await this.#driver.fs().readdir(dir, withTypes);
		}
		return this.#take();
	}
	#close(): void {
		if (this.#closed) throw closedError();
		this.#closed = true;
		this.#pending.length = 0;
		this.#entries.length = 0;
	}
	#run(op: () => Dynamic, callback?: Dynamic): Dynamic {
		if (callback != null) validateFunction(callback, "callback");
		const result = (this.#tail ?? Promise.resolve()).then(op);
		const finish = () => { if (this.#tail === tail) this.#tail = undefined; };
		const tail = result.then(finish, finish);
		this.#tail = tail;
		if (callback == null) return result;
		result.then((entry) => entry === undefined ? nextTick(callback, null) : nextTick(callback, null, entry), (error) => nextTick(callback, error));
	}
	#checkSync(): void {
		if (this.#tail) throw codedError("ERR_DIR_CONCURRENT_OPERATION", "Cannot do synchronous work on directory handle with concurrent asynchronous operations");
	}
	read(callback?: Dynamic): Dynamic { return this.#run(() => this.#read(), callback); }
	close(callback?: Dynamic): Dynamic { return this.#run(() => this.#close(), callback); }
	readSync(): Dynamic {
		this.#checkSync();
		if (this.#closed) throw closedError();
		while (!this.#entries.length) {
			const dir = this.#pending.pop();
			if (dir === undefined) return null;
			this.#entries = this.#driver.readdirSync(dir, withTypes);
		}
		return this.#take();
	}
	closeSync(): void { this.#checkSync(); this.#close(); }
	[Symbol.dispose](): void { if (!this.#closed) this.closeSync(); }
	async [Symbol.asyncDispose](): Promise<void> { if (!this.#closed) await this.close(); }
	async *[Symbol.asyncIterator](): AsyncGenerator<Dynamic> {
		try {
			for (;;) {
				const entry = await this.read();
				if (entry === null) return;
				yield entry;
			}
		} finally {
			if (!this.#closed) await this.close();
		}
	}
}

const cpErrors: Record<string, [string, string, number]> = {
	ERR_FS_CP_EINVAL: ["Invalid src or dest", "EINVAL", errno.EINVAL],
	ERR_FS_EISDIR: ["Path is a directory", "EISDIR", errno.EISDIR],
	ERR_FS_CP_DIR_TO_NON_DIR: ["Cannot overwrite non-directory with directory", "EISDIR", errno.EISDIR],
	ERR_FS_CP_NON_DIR_TO_DIR: ["Cannot overwrite directory with non-directory", "ENOTDIR", errno.ENOTDIR],
	ERR_FS_CP_EEXIST: ["Target already exists", "EEXIST", errno.EEXIST],
	ERR_FS_CP_SOCKET: ["Cannot copy a socket file", "EINVAL", errno.EINVAL],
	ERR_FS_CP_FIFO_PIPE: ["Cannot copy a FIFO pipe", "EINVAL", errno.EINVAL],
	ERR_FS_CP_UNKNOWN: ["Cannot copy an unknown file type", "EINVAL", errno.EINVAL],
	ERR_FS_CP_SYMLINK_TO_SUBDIRECTORY: ["Cannot overwrite symlink in subdirectory of self", "EINVAL", errno.EINVAL],
};

function cpError(code: string, path: string, message: string): Error {
	const [title, systemCode, number] = cpErrors[code];
	const error: Dynamic = new Error(`${title}: cp returned ${systemCode} (${message}) ${path}`);
	error.name = "SystemError";
	error.code = code;
	error.path = path;
	error.errno = number;
	error.syscall = "cp";
	error.info = { message, path, syscall: "cp", errno: number, code: systemCode };
	return error;
}

function subdir(src: string, dest: string): boolean {
	const r = relative(src, dest);
	return !isAbsolute(r) && r !== ".." && !r.startsWith(`..${sep}`);
}
function sameFile(a: Dynamic, b: Dynamic): boolean { return a.dev === b.dev && a.ino === b.ino; }
function missing(error: Dynamic): undefined { if (error.code !== "ENOENT") throw error; return undefined; }

function copyOptions(options: Dynamic): Dynamic {
	validateObject(options, "options");
	const opts = { force: true, mode: 0, ...options };
	for (const key of ["dereference", "errorOnExist", "force", "preserveTimestamps", "recursive", "verbatimSymlinks"]) {
		if (key in opts) validateBoolean(opts[key], `options.${key}`);
	}
	if ("filter" in opts) validateFunction(opts.filter, "options.filter");
	validateInt32(opts.mode ?? 0, "mode", 0, 7);
	if (opts.dereference && opts.verbatimSymlinks) {
		throw codedError("ERR_INCOMPATIBLE_OPTION_PAIR", 'Option "dereference" cannot be used in combination with option "verbatimSymlinks"', TypeError);
	}
	return opts;
}

async function copyLink(fs: Dynamic, src: string, dest: string, exists: boolean, verbatim: boolean): Promise<void> {
	const target: string = await fs.readlink(src);
	const absolute = isAbsolute(target) ? target : resolve(dirname(src), target);
	if (exists) {
		let old: string;
		try { old = await fs.readlink(dest); }
		catch (error) {
			if ((error as Dynamic).code !== "EINVAL" && (error as Dynamic).code !== "UNKNOWN") throw error;
			// Let symlink report EEXIST when the destination is not a symlink.
			return fs.symlink(verbatim ? target : absolute, dest);
		}
		old = resolve(dirname(dest), old);
		if ((await fs.stat(src)).isDirectory()) {
			if (subdir(absolute, old)) throw cpError("ERR_FS_CP_EINVAL", dest, `cannot copy ${absolute} to a subdirectory of self ${old}`);
			if (subdir(old, absolute)) throw cpError("ERR_FS_CP_SYMLINK_TO_SUBDIRECTORY", dest, `cannot overwrite ${old} with ${absolute}`);
		}
		await fs.unlink(dest);
	}
	await fs.symlink(verbatim ? target : absolute, dest);
}

async function copyTree(fs: Dynamic, src: string, dest: string, opts: Dynamic, ancestors: Set<string>, root: boolean): Promise<void> {
	if (opts.filter && !await opts.filter(src, dest)) return;
	const stat = opts.dereference ? fs.stat : fs.lstat;
	const [from, to] = await Promise.all([stat(src), stat(dest).catch(missing)]);
	const directory = from.isDirectory();
	if (to) {
		if (sameFile(from, to)) throw cpError("ERR_FS_CP_EINVAL", dest, "src and dest cannot be the same");
		if (directory && !to.isDirectory()) throw cpError("ERR_FS_CP_DIR_TO_NON_DIR", dest, `cannot overwrite non-directory ${dest} with directory ${src}`);
		if (!directory && to.isDirectory()) throw cpError("ERR_FS_CP_NON_DIR_TO_DIR", dest, `cannot overwrite directory ${dest} with non-directory ${src}`);
	}
	if (directory) {
		const descendant = () => cpError("ERR_FS_CP_EINVAL", dest, `cannot copy ${src} to a subdirectory of self ${dest}`);
		if (subdir(src, dest)) throw descendant();
		if (root || opts.dereference) {
			// Lexically unrelated paths may still enter the source through a link.
			// Check even above missing parents, before mkdir can modify the source.
			for (let dir = resolve(dirname(dest)); ; dir = dirname(dir)) {
				const st = await fs.stat(dir).catch(missing);
				if (st && sameFile(st, from)) throw descendant();
				if (dir === dirname(dir)) break;
			}
		}
	}
	if (root) await fs.mkdir(dirname(dest), { recursive: true });
	if (directory) {
		if (!opts.recursive) throw cpError("ERR_FS_EISDIR", src, `${src} is a directory (not copied)`);
		if (to && !opts.force && opts.errorOnExist) throw cpError("ERR_FS_CP_EEXIST", dest, `${dest} already exists`);
		const id = `${from.dev}:${from.ino}`;
		if (ancestors.has(id)) uvException(builtins.OSError(errno.ELOOP, "Too many levels of symbolic links"), "stat", src);
		ancestors.add(id);
		if (!to) await fs.mkdir(dest);
		for (const name of await fs.readdir(src)) await copyTree(fs, join(src, name), join(dest, name), opts, ancestors, false);
		if (!to) await fs.chmod(dest, from.mode);
		ancestors.delete(id);
	} else if (from.isSymbolicLink()) {
		await copyLink(fs, src, dest, !!to, opts.verbatimSymlinks);
	} else if (from.isFile() || from.isCharacterDevice() || from.isBlockDevice()) {
		if (to) {
			if (!opts.force) {
				if (opts.errorOnExist) throw cpError("ERR_FS_CP_EEXIST", dest, `${dest} already exists`);
				return;
			}
			await fs.unlink(dest);
		}
		await fs.copyFile(src, dest, opts.mode ?? 0);
		if (opts.preserveTimestamps) {
			if (!(from.mode & 0o200)) await fs.chmod(dest, from.mode | 0o200);
			const updated = await fs.stat(src);
			await fs.utimes(dest, updated.atimeMs / 1000, updated.mtimeMs / 1000);
		}
		await fs.chmod(dest, from.mode);
	} else {
		if (from.isSocket()) throw cpError("ERR_FS_CP_SOCKET", dest, `cannot copy a socket file: ${dest}`);
		if (from.isFIFO()) throw cpError("ERR_FS_CP_FIFO_PIPE", dest, `cannot copy a FIFO pipe: ${dest}`);
		throw cpError("ERR_FS_CP_UNKNOWN", dest, `cannot copy an unknown file type: ${dest}`);
	}
}

interface GlobState {
	parts: GlobPattern;
	active: Set<number>;
	ancestors: string[];
}

/** Bind traversal to node:fs after its shared promise object is initialized. */
export function createTraversal(driver: Driver) {
	const traversal = {
		async cp(src: Dynamic, dest: Dynamic, options: Dynamic = {}): Promise<void> {
			const opts = copyOptions(options);
			await copyTree(driver.fs(), driver.toPath(src, "src"), driver.toPath(dest, "dest"), opts, new Set(), true);
		},
		async mkdtempDisposable(prefix: Dynamic, options?: Dynamic) {
			const encoding = driver.pathEncoding(options);
			const dir: string = await driver.fs().mkdtemp(prefix);
			const absolute = resolve(dir);
			const remove = () => driver.fs().rm(absolute, { recursive: true, force: true });
			return { path: driver.encodedPath(dir, encoding), remove, [Symbol.asyncDispose]: remove };
		},
		async opendir(path: Dynamic, options?: Dynamic): Promise<Dir> {
			const root = driver.toPath(path);
			if (options != null && typeof options !== "string" && typeof options !== "object") validateObject(options, "options");
			if (options && typeof options === "object" && "bufferSize" in options) validateInteger(options.bufferSize, "options.bufferSize", 1);
			const encoding = driver.pathEncoding(options);
			const st = await submit("stat", root, true).catch((e: unknown) => uvException(e, "opendir", root));
			if ((st.st_mode & 0o170000) !== 0o040000) uvException(builtins.OSError(errno.ENOTDIR, "Not a directory"), "opendir", root);
			return new Dir(driver, path, root, encoding, !!options?.recursive);
		},
		/** A globstar can stay active for a descendant and advance to the following part at
		 * the same time. Group those states by directory so matches are yielded in scandir
		 * order before visiting child directories (last scheduled first). */
		async *glob(pattern: Dynamic, options: Dynamic = {}): AsyncGenerator<Dynamic> {
			validateObject(options, "options");
			const { cwd, followSymlinks, withFileTypes, exclude } = options;
			if (followSymlinks != null) validateBoolean(followSymlinks, "options.followSymlinks");
			const root = resolve(cwd == null ? "." : typeof cwd === "object" && cwd.protocol ? driver.toPath(cwd, "cwd") : cwd);
			if (typeof pattern === "object") validateStringArray(pattern, "patterns");
			else validateString(pattern, "patterns");
			if (exclude != null && typeof exclude !== "function") {
				if (!Array.isArray(exclude)) throw invalidArgType("options.exclude", ["Function", "string[]"], exclude);
				validateStringArray(exclude, "options.exclude");
			}
			const exclusions: GlobPattern[] = [];
			if (Array.isArray(exclude)) for (const p of exclude) exclusions.push(...compileGlob(resolve(root, p)));
			const excludeFn = typeof exclude === "function" ? exclude : undefined;
			const excluded = (full: string) => exclusions.length > 0 && matchCompiledGlob(full, exclusions);
			const yielded = new Set<string>();
			const include = (shown: string) => {
				if (yielded.has(shown) || excluded(resolve(root, shown))) return false;
				yielded.add(shown);
				return true;
			};
			const fs = driver.fs();
			const stats = new Map<string, Dynamic>();
			const stat = async (full: string) => {
				if (stats.has(full)) return stats.get(full);
				const st = await fs.lstat(full).catch(() => null);
				const entry = st && driver.dirent(basename(full), st.mode, dirname(full));
				stats.set(full, entry);
				return entry;
			};
			const listings = new Map<string, Dynamic[]>();
			const seen = new Map<string, Map<GlobPattern, Set<number>>>();
			const initial: GlobState[] = [];
			for (const raw of Array.isArray(pattern) ? pattern : [pattern]) {
				if (!raw) continue;
				for (const parts of compileGlob(raw)) initial.push({ parts, active: new Set([0]), ancestors: [] });
			}
			const queue: [string, GlobState[]][] = [[".", initial]];
			while (queue.length) {
				const [path, states] = queue.pop() as [string, GlobState[]];
				const full = resolve(root, path);
				const children = new Map<string, GlobState[]>();
				const schedule = (shown: string, state: GlobState, active: Set<number>, ancestors: string[]) => {
					const resolved = resolve(root, shown);
					if (excluded(resolved)) return;
					const group = children.get(shown);
					const next = { parts: state.parts, active, ancestors };
					if (group) group.push(next);
					else children.set(shown, [next]);
				};
				for (const state of states) {
					const { parts, active } = state;
					const last = parts.length - 1;
					const first = parts[0];
					if (active.has(0) && (first === "" || first === "." || first === ".." || (sep === "\\" && typeof first === "string" && /^[a-z]:$/i.test(first)))) {
						if (last > 0) schedule(first === "" ? sep : first === ".." ? `..${sep}` : first === "." ? "." : first + sep, state, new Set([1]), []);
						continue;
					}
					let visited = seen.get(path);
					if (!visited) { visited = new Map(); seen.set(path, visited); }
					let indexes = visited.get(parts);
					if (!indexes) { indexes = new Set(); visited.set(parts, indexes); }
					for (const i of active) {
						if (indexes.has(i)) active.delete(i);
						else indexes.add(i);
					}
					if (!active.size || excluded(full)) continue;
					const self = await stat(full);
					if (!self) continue;
					let directory = self.isDirectory();
					if (self.isSymbolicLink()) directory = !followSymlinks || !!(await fs.stat(full).catch(() => null))?.isDirectory();
					const terminal = active.has(last) || (parts[last] === "" && directory && parts[last - 1] === GLOBSTAR && active.has(last - 1));
					const end = parts[last];
					if (terminal && typeof end === "string") {
						const entry = end ? await stat(join(full, end)) : self;
						const shown = join(path, end);
						if (entry && (end || directory) && include(shown)) yield withFileTypes ? entry : shown;
						if (active.size === 1 && active.has(last)) continue;
					} else if (terminal && end === GLOBSTAR && (path !== "." || first === "." || last === 0)) {
						if (include(path)) yield withFileTypes ? self : path;
					}
					if (!directory) continue;
					let ancestors = state.ancestors;
					if (followSymlinks) {
						const real = await fs.realpath(full).catch(() => null);
						if (real == null || ancestors.includes(real)) continue;
						ancestors = [...ancestors, real];
					}
					let entries: Dynamic[];
					const only = active.size === 1 ? parts[active.values().next().value as number] : undefined;
					if (typeof only === "string") {
						const literal = await stat(join(full, only));
						if (!literal) continue;
						entries = [literal];
					} else {
						const cached = listings.get(full);
						if (cached) entries = cached;
						else {
							entries = await fs.readdir(full, withTypes).catch(() => []);
							listings.set(full, entries);
						}
					}
					for (const entry of entries) {
						const name = typeof only === "string" ? only : entry.name;
						const shown = join(path, name);
						const absolute = join(full, name);
						stats.set(absolute, entry);
						const dir = entry.isDirectory() || (followSymlinks && entry.isSymbolicLink() && !!(await fs.stat(absolute).catch(() => null))?.isDirectory());
						const next = new Set<number>();
						for (const i of active) {
							const p = parts[i];
							if (p === GLOBSTAR) {
								const after = parts[i + 1];
								const matches = after === name || (after instanceof RegExp && after.test(name));
								if ((name.startsWith(".") && !matches) || (excludeFn && excludeFn(withFileTypes ? entry : name))) continue;
								if (dir) next.add(i);
								else if (i === last && include(shown)) yield withFileTypes ? entry : shown;
								if (matches && i + 1 === last && !terminal) {
									if (include(shown)) yield withFileTypes ? entry : shown;
								} else if (matches && dir && i + 2 <= last) next.add(i + 2);
								if ((matches || first === ".") && (dir || entry.isSymbolicLink()) && i + 1 <= last) next.add(i + 1);
								if (after === ".." && dir) {
									for (const from of [path, join(path, "..")]) {
										if (i + 1 < last) schedule(from, state, new Set([i + 2]), ancestors);
										else if (include(from)) yield withFileTypes ? await stat(resolve(root, from)) : from;
									}
								}
							} else if (p === name || (p instanceof RegExp && p.test(name))) {
								if (i === last) {
									if (include(shown)) yield withFileTypes ? entry : shown;
								} else if (typeof p === "string" || dir) next.add(i + 1);
							}
						}
						if (next.size && !(dir && excluded(absolute + sep)) && !(excludeFn && excludeFn(withFileTypes ? entry : shown))) {
							schedule(shown, state, next, ancestors);
						}
					}
				}
				for (const child of children) queue.push(child);
			}
		},
	};
	// Like Bun's builtin generator, advertise the prototype its iterators actually use.
	traversal.glob.prototype = ObjectGetPrototypeOf(traversal.glob.prototype);
	return traversal;
}
