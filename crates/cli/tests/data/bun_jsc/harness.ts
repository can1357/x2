// RUN: %s
// STDOUT: harness.out
// CWD: %t
// ENV: TZ=UTC

import { heapStats } from "bun:jsc";
const stats = heapStats();
console.log(typeof stats.objectTypeCounts, stats.objectCount > 0);
