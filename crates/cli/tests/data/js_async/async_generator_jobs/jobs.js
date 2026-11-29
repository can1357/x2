// RUN: --jit=off --baseline=off %s before yield
// RUN: --jit=on --baseline=on %s before yield
// RUN: --jit=off --baseline=off %s after await
// RUN: --jit=on --baseline=on %s after await
// RUN: --jit=off --baseline=off %s queued by job
// RUN: --jit=on --baseline=on %s queued by job
// STDOUT: first job
// STDOUT: second job
// STDOUT: item 1
const mode = process.argv.slice(2).join(" ");
function queueJobs() {
    queueMicrotask(() => {
        console.log("first job");
        queueMicrotask(() => console.log("second job"));
    });
}
async function* stream() {
    if (mode !== "before yield") await 0;
    if (mode !== "queued by job") queueJobs();
    yield 1;
}
async function consume() {
    if (mode === "queued by job") queueMicrotask(queueJobs);
    for await (const value of stream()) console.log("item", value);
}
consume();
