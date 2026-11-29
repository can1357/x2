const m = import.meta;
const dir = m.dir;
const rel = (v) => String(v).replaceAll(dir.slice(0, dir.lastIndexOf("/")), "{root}");
console.log(rel(m.url), rel(m.path), rel(m.dir), rel(m.dirname), rel(m.filename), m.file, m.main);
console.log(JSON.stringify(Reflect.ownKeys(m)), Object.getPrototypeOf(m) === null, "url" in m, "nope" in m);
console.log(rel(m.resolve("./x.js")), rel(m.resolve("./meta.mjs")), m.resolve("fs"), m.resolve("node:path"), m.resolve("bun"));
console.log(rel(m.resolveSync("./meta.mjs")), m.resolveSync("fs"));
console.log(m.env === process.env, typeof m.require, m.require === require, typeof __filename, rel(__dirname), typeof module, typeof exports);
m.custom = 1; m.url = "changed";
console.log(JSON.stringify(Reflect.ownKeys(m)), m.custom, m.url);
try { m.resolveSync("./missing.js"); } catch (e) { console.log(e.name, e.code, rel(e.message), e instanceof Error, e.importKind, e.specifier); }
try { m.resolve("no-such-pkg"); } catch (e) { console.log(e.name, e.code, rel(e.message)); }
