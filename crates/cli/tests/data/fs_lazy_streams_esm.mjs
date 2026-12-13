// RUN: %tiers %s
// STDOUT-FILE: fs_lazy_streams_esm.out
// `import { ReadStream } from "node:fs"` binds through node:fs's stream accessors.
import fs, { FileReadStream, FileWriteStream, ReadStream, WriteStream, promises, createWriteStream } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

console.log(typeof ReadStream, ReadStream.name, ReadStream === fs.ReadStream, FileReadStream === ReadStream);
console.log(typeof WriteStream, WriteStream.name, WriteStream === fs.WriteStream, FileWriteStream === WriteStream);
console.log(promises === fs.promises, typeof promises.open);
const dir = fs.mkdtempSync(join(tmpdir(), "x2-lazy-"));
const file = join(dir, "a.txt");
const out = createWriteStream(file);
console.log(out instanceof WriteStream, out instanceof FileWriteStream);
out.end("lazy\n", () => {
  const input = new ReadStream(file, { encoding: "utf8" });
  input.on("data", (chunk) => console.log("read", JSON.stringify(chunk)));
  input.on("close", () => fs.rmSync(dir, { recursive: true }));
});
