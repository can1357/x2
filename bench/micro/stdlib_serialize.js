// Serialization: JSON.stringify and JSON.parse of a small object.
// The JavaScript counterparts of the library kernels in docs/roadmap/stdlib-in-rust.md (P0,
// "Library rows in the micro table"): one loop per operation, sized at about 8 ms under bun.

const OBJ = { value: 12345, name: "abc", items: [1, 2.5, "x", null, true], nested: { a: 1 } };
const TEXT = JSON.stringify(OBJ);

function jsonStringify(n) {
    let text = "";
    for (let i = 0; i < n; i++) text = JSON.stringify(OBJ);
    return text;
}

function jsonParse(n) {
    let value = null;
    for (let i = 0; i < n; i++) value = JSON.parse(TEXT);
    return value.items.length;
}

function main() {
    console.log(jsonStringify(110000), jsonParse(80000));
}

main();
