// RUN: %tiers %s
// STDOUT-FILE: harness_imports.out
// ONLY: macos
// CWD: %t

// The `bun` imports of Bun's test/harness.ts resolve.
import { gc, sleepSync, spawnSync, unsafe, which } from "bun";
console.log(typeof gc, typeof sleepSync, typeof spawnSync, typeof unsafe, typeof which, typeof Bun.version);
console.log(spawnSync([which("true")!]).exitCode, unsafe.gcAggressionLevel(), typeof gc(true));
