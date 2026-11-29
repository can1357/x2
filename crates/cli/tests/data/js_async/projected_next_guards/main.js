// RUN: --jit=off --baseline=off %s
// RUN: --baseline=always %s
// STDOUT: 5450 queued,delivered

const order = [];
async function* source() {
    for (let i = 0; i < 100; i++) {
        if (i === 40) queueMicrotask(() => order.push("queued"));
        yield i;
    }
}
async function* relay(it) {
    for (let i = 0; i < 101; i++) {
        if (i === 64) it.next = async () => ({value: 500, done: false});
        if (i === 65) delete it.next;
        const n = (await it.next()).value;
        if (n === 40) order.push("delivered");
        yield n;
    }
}
async function run() {
    let sum = 0;
    for await (const n of relay(source())) sum += n;
    console.log(sum, order.join(","));
}
run();
