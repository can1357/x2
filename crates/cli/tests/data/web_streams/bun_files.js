// RUN: %tiers %s
// STDOUT-FILE: bun_files.out

import { closeSync, openSync, readSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

const dir = join(tmpdir(), `x2-bun-files-${process.pid}`);
const path = join(dir, "sub", "a.json");
async function error(fn) {
    try { await fn(); } catch (e) { return `${e.code}:${e.syscall}`; }
    throw new Error("expected file operation to fail");
}
try {
    const lazy = Bun.file(path);
    console.log("missing", lazy.name === path, lazy.type, lazy instanceof Blob, lazy instanceof File, await error(() => lazy.text()));
    const missing = Bun.file(path);
    console.log("exists", await missing.exists(), missing.size, await error(() => Bun.write(path, "!", { createPath: false })));
    console.log("nested write", await Bun.write(path, '{"n":3}'));
    console.log("json", (await lazy.json()).n, lazy.size, await lazy.exists(), lazy.lastModified > 0);
    const stat = await lazy.stat();
    console.log("stat", stat.isFile(), stat.size, await Bun.file(dir).exists(), await error(() => Bun.file(dir).text()));
    const slice = lazy.slice(1, -1);
    console.log("slice", slice.size, slice.name === path, slice.type, await slice.text(), await slice.slice(1, 2).text());
    const lazySlice = Bun.file(path).slice(5, 12);
    console.log("lazy bound", lazySlice.size, await lazySlice.text(), await lazySlice.stream().text());
    const data = new Uint8Array([0, 65, 66, 0]);
    console.log("replace", await lazy.write(data.subarray(1, 3)), await Bun.file(path).text(), await new Blob([Bun.file(path)]).text());
    console.log("copy", await Bun.write(path + ".copy", Bun.file(path).slice(1, 2)), await Bun.file(path + ".copy").text());
    writeFileSync(path, "0123456789");
    const fd = openSync(path, "r+");
    try {
        const f = Bun.file(fd);
        const buf = new Uint8Array(1);
        readSync(fd, buf, 0, 1);
        console.log("borrowed", f.name, f.type, f.size, await f.slice(3, 5).text(), await f.text());
        console.log("fd write", await Bun.write(fd, "x"), await Bun.file(path).text());
    } finally { closeSync(fd); }
    console.log("bad fd", await error(() => Bun.file(fd).text()));
    const writer = Bun.file(path).writer();
    console.log("sink", writer.write("X"), writer.flush(), writer.write(new Uint8Array([89])), writer.end(), await Bun.file(path).text());
    console.log("stdio", Bun.stdin === Bun.stdin, Bun.stdout instanceof Blob, Bun.stderr.type, Bun.stdout.name, Bun.stdout === Bun.file(1));
    await lazy.unlink();
    console.log("reopen", await Bun.file(path).exists(), await error(() => Bun.file(path).text()));
} finally { rmSync(dir, { recursive: true, force: true }); }
