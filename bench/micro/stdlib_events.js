// Events: EventEmitter.emit to one listener.
// The JavaScript counterparts of the library kernels in docs/roadmap/stdlib-in-rust.md (P0,
// "Library rows in the micro table"): one loop per operation, sized at about 8 ms under bun.
const { EventEmitter } = require("events");

function emit(n) {
    const emitter = new EventEmitter();
    let sum = 0;
    emitter.on("x", (value) => {
        sum += value;
    });
    for (let i = 0; i < n; i++) emitter.emit("x", i);
    return sum;
}

function main() {
    console.log(emit(600000));
}

main();
