// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --jit-hotloop=3 %s
// STDOUT: async_iterator_capture.out

(async () => {
    const map = new Map([[1, 11], [2, 22]]);
    const cursor = map.keys();
    const proto = Object.getPrototypeOf(cursor);
    const next = proto.next;
    let gets = 0, sum = 0;
    Object.defineProperty(proto, "next", {configurable: true, get() {
        if (this !== cursor) throw new Error("wrong async receiver");
        gets++;
        return next;
    }});
    for await (const k of cursor) {
        if (!sum) Object.defineProperty(proto, "next", {
            configurable: true, writable: true, value() { return {done: true}; }
        });
        sum += k;
    }
    const values = await Promise.all(map.values());
    if (sum !== 3 || gets !== 1 || values.length || Object.keys(Object.fromEntries(map)).length)
        throw new Error("sync acquisition");
    console.log("capture ok");
})();
