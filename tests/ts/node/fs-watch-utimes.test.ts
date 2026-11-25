// Oracle: `node --no-warnings tests/ts/node/fs-watch-utimes.test.ts` and `x2 tests/ts/node/fs-watch-utimes.test.ts` print the same stdout.
//
// The timestamps are set with the `utimes` family and read back with `statSync`. The watchers
// await real filesystem events: a write is repeated until the watch reports it (so the write
// lands after the asynchronous native registration), and `watchFile`'s first poll, creation
// and growth are each awaited, so no result depends on how long anything takes.
import * as fs from "node:fs";
import * as fsp from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";

const dir = fs.mkdtempSync(join(tmpdir(), "x2-fs-watch-"));
const file = join(dir, "a.txt");
fs.writeFileSync(file, "hello");

const ATIME = 1_600_000_000;
const MTIME = 1_600_000_500;
const seconds = (ms: number): number => Math.round(ms / 1000);

// --- utimes: numbers, Date, numeric string, and the promise API -------------------------
fs.utimesSync(file, ATIME, MTIME);
console.log("numbers", seconds(fs.statSync(file).atimeMs), seconds(fs.statSync(file).mtimeMs));
fs.utimesSync(file, new Date(ATIME * 1000), String(MTIME));
console.log("date-string", seconds(fs.statSync(file).atimeMs), seconds(fs.statSync(file).mtimeMs));
await fsp.utimes(file, ATIME, MTIME);
console.log("promise", seconds(fs.statSync(file).mtimeMs), fsp.utimes === fs.promises.utimes);
await fsp.lutimes(file, ATIME, MTIME);
console.log("promise-lutimes", seconds(fs.lstatSync(file).mtimeMs));

// --- futimes: the descriptor form -------------------------------------------------------
const fd = fs.openSync(file, "r+");
fs.futimesSync(fd, ATIME, MTIME);
console.log("futimesSync", seconds(fs.fstatSync(fd).mtimeMs));
const futimesDone = Promise.withResolvers<Error | null>();
fs.futimes(fd, ATIME, MTIME, (error) => futimesDone.resolve(error ?? null));
console.log("futimes", await futimesDone.promise, seconds(fs.fstatSync(fd).mtimeMs));
fs.closeSync(fd);

// --- lutimes: the link's own times, not its target's ------------------------------------
const link = join(dir, "link.txt");
fs.symlinkSync(file, link);
fs.utimesSync(file, MTIME, MTIME);
fs.lutimesSync(link, ATIME, MTIME);
console.log("lutimesSync", seconds(fs.lstatSync(link).mtimeMs), seconds(fs.statSync(file).mtimeMs));

// --- errors -----------------------------------------------------------------------------
/** `error.code` for a coded error, or the value itself when it carries none. */
function codeOf(error: unknown): string {
	if (error !== null && typeof error === "object" && "code" in error) return String(error.code);
	return String(error);
}
/** Runs `run` and reports the thrown error's code, or `"no-error"`. */
function thrownCode(run: () => unknown): string {
	try {
		run();
		return "no-error";
	} catch (error) {
		return codeOf(error);
	}
}
console.log("missing", thrownCode(() => fs.utimesSync(join(dir, "nope"), 1, 2)));
console.log("bad-time-object", thrownCode(() => fs.utimesSync(file, {}, 2)));
console.log("bad-time-string", thrownCode(() => fs.utimesSync(file, 1, "abc")));
console.log("bad-path", thrownCode(() => fs.utimesSync(null as unknown as string, 1, 2)));
console.log("bad-fd", thrownCode(() => fs.futimesSync("x" as unknown as number, 1, 2)));
console.log("bad-callback", thrownCode(() => fs.utimes(file, 1, 2, "nope" as unknown as () => void)));
const asyncMissing = Promise.withResolvers<string>();
fs.utimes(join(dir, "nope"), 1, 2, (error) => asyncMissing.resolve(error ? codeOf(error) : "no-error"));
console.log("async-missing", await asyncMissing.promise);

// --- fs.watch: a directory event, both encodings, and one close ------------------------
// A created file reports `rename` on every platform (a modification is `rename` on macOS's
// FSEvents but `change` on Linux's inotify, so it cannot be the oracle's stable field).
const created = join(dir, "created.txt");
fs.mkdirSync(join(dir, "under"));
const nested = join("under", "child.txt");
const nestedName = Promise.withResolvers<boolean>();
const reported = Promise.withResolvers<{ eventType: string; filename: string }>();
const bufferName = Promise.withResolvers<boolean>();
const watcher = fs.watch(dir, { persistent: false }, (eventType, filename) => {
	if (filename === "created.txt") reported.resolve({ eventType, filename });
});
const bufferedWatcher = fs.watch(dir, { persistent: false, recursive: true, encoding: "buffer" }, (_eventType, filename) => {
	if (!Buffer.isBuffer(filename)) return;
	if (filename.toString() === "created.txt") bufferName.resolve(true);
	if (filename.toString() === nested) nestedName.resolve(true);
});
// The awaited signal is the filesystem event itself; the interval only recreates the file so
// that a write lands after the (asynchronous) native registration, and the guard turns a
// watch that never fires into a visible failure instead of a hang. Real time is inherent
// here — the OS delivers the event, so a fake clock cannot drive it.
const activity = setInterval(() => {
	try {
		fs.unlinkSync(created);
	} catch {
		// The previous attempt may already have removed it.
	}
	fs.writeFileSync(created, "x");
	fs.writeFileSync(join(dir, nested), "y");
}, 50);
const guard = setTimeout(() => {
	reported.resolve({ eventType: "timeout", filename: "" });
	bufferName.resolve(false);
	nestedName.resolve(false);
}, 10000);
const event = await reported.promise;
const sawBuffer = await bufferName.promise;
const sawNested = await nestedName.promise;
clearInterval(activity);
clearTimeout(guard);
if (!sawNested) throw new Error("recursive watch did not report a nested relative filename");
console.log("watch", event.eventType, event.filename, sawBuffer);
let closes = 0;
watcher.on("close", () => { closes += 1; });
watcher.close();
bufferedWatcher.close();
await new Promise((resolve) => setImmediate(resolve));
console.log("close", closes);
watcher.close();
await new Promise((resolve) => setImmediate(resolve));
console.log("close-again", closes);
console.log("watch-missing", thrownCode(() => fs.watch(join(dir, "nope"))));

// --- an AbortSignal closes the watcher, whether it aborts now or already has ------------
const controller = new AbortController();
const aborting = fs.watch(dir, { persistent: false, signal: controller.signal });
let abortCloses = 0;
aborting.on("close", () => { abortCloses += 1; });
controller.abort();
const preAborted = new AbortController();
preAborted.abort();
const preAborting = fs.watch(dir, { persistent: false, signal: preAborted.signal });
let preAbortCloses = 0;
preAborting.on("close", () => { preAbortCloses += 1; });
await new Promise((resolve) => setImmediate(resolve));
console.log("watch-abort-close", abortCloses, preAbortCloses);

// --- watchFile: missing, created, then grown -------------------------------------------
const polled = join(dir, "polled.txt");
const firstPoll = Promise.withResolvers<null>();
const createdStats = Promise.withResolvers<[number, number]>();
const grown = Promise.withResolvers<[number, number]>();
fs.watchFile(polled, { interval: 20 }, (curr, prev) => {
	if (curr.size === 0 && prev.size === 0) firstPoll.resolve(null);
	else if (curr.size === 4 && prev.size === 0) createdStats.resolve([curr.size, prev.size]);
	else if (curr.size > prev.size) grown.resolve([curr.size, prev.size]);
});
await firstPoll.promise; // the poll loop is running and the file is missing
fs.writeFileSync(polled, "1234");
console.log("watchFile-created", (await createdStats.promise).join(","));
await fsp.appendFile(polled, "567");
console.log("watchFile-grown", (await grown.promise).join(","));
fs.unwatchFile(polled);

// --- ref()/unref() return the watcher ---------------------------------------------------
const reffed = fs.watch(dir, { persistent: false });
console.log("watch-ref", reffed.ref() === reffed, reffed.unref() === reffed);
reffed.close();

try {
	fs.rmSync(dir, { recursive: true, force: true });
} catch {
	// Leaving the temporary directory behind is not part of the observed behaviour.
}
