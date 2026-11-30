// Paths: path.join and path.basename.
// The JavaScript counterparts of the library kernels in docs/roadmap/stdlib-in-rust.md (P0,
// "Library rows in the micro table"): one loop per operation, sized at about 8 ms under bun.
const path = require("path");

function joinBasename(n) {
    let joined = "";
    let base = "";
    for (let i = 0; i < n; i++) {
        joined = path.join("/usr/lib", "python", "x.py");
        base = path.basename("/usr/lib/python/x.py");
    }
    return `${joined} ${base}`;
}

function main() {
    console.log(joinBasename(58000));
}

main();
