// Text: util.format and util.inspect.
// The JavaScript counterparts of the library kernels in docs/roadmap/stdlib-in-rust.md (P0,
// "Library rows in the micro table"): one loop per operation, sized at about 8 ms under bun.
const util = require("util");

const OBJ = { value: 12345, name: "abc", items: [1, 2.5, "x", null, true], nested: { a: 1 } };

function formatInspect(n) {
    let length = 0;
    for (let i = 0; i < n; i++) {
        length = util.format("%s %d", "a", i).length;
        length += util.inspect(OBJ).length;
    }
    return length;
}

function main() {
    console.log(formatInspect(2800));
}

main();
