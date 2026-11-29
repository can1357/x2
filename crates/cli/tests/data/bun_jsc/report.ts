import { startSamplingProfiler } from "bun:jsc";
startSamplingProfiler("missing/profiles", 100);
function fib(n: number): number { return n < 2 ? n : fib(n - 1) + fib(n - 2); }
const start = performance.now();
while (performance.now() - start < 50) fib(15);
console.log("done");
