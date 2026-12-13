// RUN: %tiers %s
// STDOUT-FILE: fs_lazy_streams.out
// node:fs's ReadStream, WriteStream, FileReadStream and FileWriteStream are accessors that load
// the stream classes on first use (Node's lazyLoadStreams), and `promises` a getter.
const loaded = () => process.moduleLoadList.some((entry) => /^NativeModule internal\/fs\/(streams|file-stream)$/.test(entry));
const fs = require("node:fs");
console.log("loaded at require", loaded());
const shape = (key) => {
  const d = Object.getOwnPropertyDescriptor(fs, key);
  return [typeof d.get, d.get && d.get.name, d.get && d.get.length, typeof d.set, d.set && d.set.name, d.set && d.set.length, d.enumerable, d.configurable, "value" in d].join(" ");
};
for (const key of ["ReadStream", "WriteStream", "FileReadStream", "FileWriteStream", "promises"]) console.log(key, shape(key));
console.log("keys", ["ReadStream", "WriteStream", "FileReadStream", "FileWriteStream", "promises"].map((key) => Object.keys(fs).includes(key)).join(" "));
console.log("loaded after descriptors", loaded());
const ReadStream = fs.ReadStream;
console.log("loaded after access", loaded(), typeof ReadStream, ReadStream.name, fs.FileReadStream === ReadStream, fs.WriteStream.name, fs.FileWriteStream === fs.WriteStream);
console.log("still accessors", shape("ReadStream"));
const original = fs.ReadStream;
class Custom extends original {}
fs.FileReadStream = Custom;
console.log("legacy set", fs.FileReadStream === Custom, fs.ReadStream === original);
fs.ReadStream = Custom;
const stream = fs.createReadStream(__filename, { start: 0, end: 1 });
console.log("createReadStream uses the set class", stream instanceof Custom);
stream.destroy();
fs.ReadStream = original;
fs.FileReadStream = original;
console.log("promises", fs.promises === fs.promises, typeof fs.promises.readFile, fs.promises === require("node:fs/promises"));
(async () => {
  const ns = await import("node:fs");
  console.log("esm", ns.ReadStream === fs.ReadStream, ns.WriteStream === fs.WriteStream, ns.FileReadStream === fs.ReadStream, ns.FileWriteStream === fs.WriteStream, ns.default === fs, ns.promises === fs.promises);
  console.log("esm keys", ["ReadStream", "WriteStream", "FileReadStream", "FileWriteStream", "promises"].map((key) => key in ns).join(" "));
})();
