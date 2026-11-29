// RUN: %s
// STDOUT: ts_microtasks.out

async function run(): Promise<void> {
    console.log("first");
    await null;
    console.log("last");
}
run();
console.log("middle");
