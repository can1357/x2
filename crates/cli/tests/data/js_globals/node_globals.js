// RUN: %tiers %s
// STDOUT: true true true
// STDOUT: process,Buffer
// STDOUT: process,Buffer
// STDOUT: object function
// STDOUT: process,Buffer
// STDOUT: true,true,true true,true,true
// STDOUT: process,Buffer
// STDOUT: 1 false
// Node's `process` and `Buffer` load on first use (ADR 0215) yet keep the place, attributes
// and enumerability the eager bootstrap gave them (Bun's data properties): right after the
// language's globals, before and after loading, whatever loaded first.

const after = (names) => {
    const at = names.indexOf("decodeURIComponent");
    return names.slice(at + 1, at + 3).join();
};
let inLoop = [];
for (const key in globalThis) if (key === "process" || key === "Buffer") inLoop.push(key);
console.log("process" in globalThis, Object.keys(globalThis).includes("Buffer"), inLoop.length === 2);
console.log(after(Object.getOwnPropertyNames(globalThis)));
// Another host global loaded first does not move them.
void URL;
console.log(after(Reflect.ownKeys(globalThis)));
console.log(typeof process.argv, typeof Buffer.from);
console.log(after(Object.getOwnPropertyNames(globalThis)));
const flags = (name) => {
    const d = Object.getOwnPropertyDescriptor(globalThis, name);
    return [d.writable, d.enumerable, d.configurable].join();
};
console.log(flags("process"), flags("Buffer"));
inLoop = [];
for (const key in globalThis) if (key === "process" || key === "Buffer") inLoop.push(key);
console.log(inLoop.join());
globalThis.Buffer = 1;
delete globalThis.process;
console.log(Buffer, "process" in globalThis);
