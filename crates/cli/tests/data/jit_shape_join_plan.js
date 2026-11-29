// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s
// STDOUT: jit_shape_join_plan.js.out

// A loop that joins an unchanged array of strings and only reads content-derived facts of
// the result: the join, the case conversion and both split lengths leave the loop.
function main() {
    const words = [];
    for (let i = 0; i < 12; i++) words.push("alpha", "Beta", "gamma", "DELTA");
    let t = 0;
    for (let k = 0; k < 20000; k++) {
        const line = words.join(" ");
        t += line.toUpperCase().split(" ").length + line.split("a").length + line.toLowerCase().split("").length;
    }
    console.log(t);
}

main();
