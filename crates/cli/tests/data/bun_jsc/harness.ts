// RUN: %s
// CWD: %t
// ENV: TZ=UTC

import { heapStats } from "bun:jsc";
const stats = heapStats();
// STDOUT: object true
console.log(typeof stats.objectTypeCounts, stats.objectCount > 0);
