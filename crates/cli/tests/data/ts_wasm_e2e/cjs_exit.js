// RUN: %tiers %s
// EXIT: 5
// STDOUT: cjs_exit.out

process.on("exit", (c) => console.log("exiting", c));
console.log("before");
setTimeout(() => console.log("never"), 1000);
try { process.exit(5); } catch { console.log("caught"); }
console.log("after");
