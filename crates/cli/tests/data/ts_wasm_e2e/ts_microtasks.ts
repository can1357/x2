// RUN: %s
// STDOUT: first
// STDOUT: middle
// STDOUT: last

async function run(): Promise<void> {
    console.log("first");
    await null;
    console.log("last");
}
run();
console.log("middle");
