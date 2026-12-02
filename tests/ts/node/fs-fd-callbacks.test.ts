// Oracle: `node --no-warnings tests/ts/node/fs-fd-callbacks.test.ts` and `x2 tests/ts/node/fs-fd-callbacks.test.ts` print the same stdout.
//
// The callback forms of the descriptor operations (`write`, `writev`, `readv`, `fsync`,
// `fdatasync`, `ftruncate`, `fchmod`) and `util.promisify(fs.write)`: each result is read
// back from the file, so a call that resolves without writing fails.
import * as fs from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { promisify } from "node:util";

const dir = fs.mkdtempSync(join(tmpdir(), "x2-fs-fd-"));
const file = join(dir, "a.txt");
const fd = fs.openSync(file, "w+");
function call<T extends unknown[]>(fn: (...args: never[]) => void, ...args: unknown[]): Promise<T> {
	const { promise, resolve, reject } = Promise.withResolvers<T>();
	const done = (error: Error | null, ...rest: unknown[]): void => (error ? reject(error) : resolve(rest as T));
	Reflect.apply(fn, undefined, [...args, done]);
	return promise;
}
const contents = (): string => fs.readFileSync(file, "utf8");

const buffer = Buffer.from("hello world");
const [written, same] = await call<[number, Buffer]>(fs.write, fd, buffer);
console.log("buffer", written, same === buffer, contents());

const [part] = await call<[number]>(fs.write, fd, Buffer.from("XXabcXX"), 2, 3, 0);
console.log("offset-length-position", part, contents());

const [opts] = await call<[number]>(fs.write, fd, Buffer.from("--WORLD--"), { offset: 2, length: 5, position: 6 });
console.log("options", opts, contents());

const [chars, text] = await call<[number, string]>(fs.write, fd, "héllo", 0, "utf8");
console.log("string", chars, text, contents());

const [vec, buffers] = await call<[number, Buffer[]]>(fs.writev, fd, [Buffer.from("ab"), Buffer.from("cd")], 0);
console.log("writev", vec, buffers.length, contents());

const into = [Buffer.alloc(3), Buffer.alloc(4)];
const [got] = await call<[number]>(fs.readv, fd, into, 0);
console.log("readv", got, into.map(b => b.toString()).join("|"));

const promised = await promisify(fs.write)(fd, Buffer.from("PROMISE"), 0, 7, 0);
console.log("promisify", promised.bytesWritten, Buffer.isBuffer(promised.buffer), contents());

await call(fs.fsync, fd);
await call(fs.fdatasync, fd);
await call(fs.ftruncate, fd, 4);
console.log("ftruncate", JSON.stringify(contents()));
await call(fs.fchmod, fd, 0o600);
console.log("fchmod", (fs.fstatSync(fd).mode & 0o777).toString(8));

const failed = await call(fs.write, 9999, Buffer.from("x")).then(() => "ok", (error: NodeJS.ErrnoException) => error.code);
console.log("bad-fd", failed);

let sync = "none";
try {
	fs.write(-1, Buffer.from("x"), () => {});
} catch (error) {
	sync = (error as NodeJS.ErrnoException).code ?? "thrown";
}
console.log("negative-fd", sync);

fs.closeSync(fd);
fs.rmSync(dir, { recursive: true });
