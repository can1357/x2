// Oracle: bun and x2 print identical stdout for this file.
// After process.exit() no queued job runs: not a promise reaction, a tick or a timer.
Promise.resolve().then(() => console.log("microtask after exit"));
process.nextTick(() => console.log("tick after exit"));
setTimeout(() => console.log("timer after exit"), 0);
process.on("exit", (code) => console.log("exit event", code));
console.log("before exit");
process.exit(0);
