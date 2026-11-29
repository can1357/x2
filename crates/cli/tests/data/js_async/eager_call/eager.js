// RUN: --jit=on --jit-hotloop=4 --gc-verify %s
// RUN: --jit=off --baseline=off %s

let log = [];
async function child(i) {
    if (i === 100) queueMicrotask(() => log.push("queued"));
    if (i === 101) throw "bad";
    if (i === 102) return {then(resolve) { log.push("adopt"); resolve(17); }};
    if (i === 103) { await 0; log.push("child"); }
    return i;
}
async function loop() {
    for (let i = 0; i < 110; i++) {
        try {
            const v = await child(i);
            if (i >= 100 && i <= 103) log.push(v);
        } catch (e) { log.push(e); }
    }
}
await loop();
// STDOUT: queued,100,bad,adopt,17,child,103
console.log(log.join(","));
