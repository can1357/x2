// RUN: %s
// STDOUT: main.ts.out
// STDERR: ../../empty.out

import { next } from "./mid.ts";
const log: string[] = (globalThis as any).log;
log.push("main " + next);
console.log(log.join(","));
try { await import("./uses_bad.ts"); } catch (e: any) { console.log("rejected", e.message); }
const pending = import("./slow.ts");
const user = await import("./sync_user.ts");
console.log("sync importer saw", user.seen, (await pending).done);
