// Oracle: `node --no-warnings tests/ts/node/lazy-builtins.test.ts` and `x2 tests/ts/node/lazy-builtins.test.ts` print the same stdout.
// Builtins x2 makes or loads on first use to keep the start-up heap small: what they show must
// not depend on that.
import * as fs from "node:fs";
import * as os from "node:os";

// `os.homedir()` and `os.tmpdir()` read the environment without Python's `os` module.
console.log(os.homedir() === process.env.HOME, typeof os.tmpdir(), os.tmpdir().endsWith("/") && os.tmpdir() !== "/");

// `fs.realpathSync` and `fs.promises.realpath` take normalized absolute paths as they are.
const dir = fs.realpathSync(fs.mkdtempSync(`${os.tmpdir()}/lazy-builtins-`));
fs.mkdirSync(`${dir}/a/b`, { recursive: true });
fs.symlinkSync(`${dir}/a/b`, `${dir}/link`);
for (const path of [`${dir}/a/b`, `${dir}/a/b/`, `${dir}//a/./b`, `${dir}/a/../a/b`, `${dir}/link`, `${dir}/link/..`]) {
	console.log(fs.realpathSync(path).slice(dir.length), (await fs.promises.realpath(path)).slice(dir.length));
}
for (const path of [`${dir}/missing`, `${dir}/.missing`]) {
	try { fs.realpathSync(path); } catch (error) { console.log((error as NodeJS.ErrnoException).code, (error as NodeJS.ErrnoException).path === path); }
}
fs.rmSync(dir, { recursive: true });

// A function's `name`, redefined with the built-in attributes, is still a plain own property.
const show = (f: Function) => JSON.stringify([f.name, Object.getOwnPropertyDescriptor(f, "name"), Object.getOwnPropertyNames(f)]);
function original(a: number, b: number) { return a + b; }
Object.defineProperty(original, "name", { value: "renamed", configurable: true });
console.log(show(original), original(1, 2));
Object.defineProperty(original, "name", { value: "again" });
console.log(show(original));
Object.defineProperty(original, "name", { value: "loud", enumerable: true });
console.log(show(original), Object.keys(original).join(","));
const arrow = (x: number) => x;
Object.defineProperty(arrow, "name", { value: 42, configurable: true });
console.log(show(arrow));
const gone = function kept() {};
delete (gone as { name?: string }).name;
console.log(show(gone), Object.getPrototypeOf(gone).name === "");
const frozen = function solid() {};
Object.defineProperty(frozen, "name", { value: "solid", configurable: false });
console.log(show(frozen));
try { Object.defineProperty(frozen, "name", { value: "other" }); } catch (error) { console.log((error as Error).name); }
class Named { static label() { return "x"; } }
Object.defineProperty(Named, "name", { value: "Renamed", configurable: true });
console.log(Named.name, new Named() instanceof Named, String(Object.getOwnPropertyNames(Named)));
