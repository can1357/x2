// RUN: %s
// STDOUT: handled in the same turn
// STDOUT: handled by a later job
// STDERR: ../../empty.out

const p = Promise.reject(new Error("late"));
p.catch(() => console.log("handled in the same turn"));
const q = Promise.reject(2);
Promise.resolve().then(() => q.catch(() => console.log("handled by a later job")));
