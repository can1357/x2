// RUN: %tiers %s
// EXIT: 5

process.on("exit", (c) => console.log("exiting", c));
// STDOUT: before
console.log("before");
setTimeout(() => console.log("never"), 1000);
try { process.exit(5); } catch { console.log("caught"); }
// STDOUT: exiting 5
console.log("after");
