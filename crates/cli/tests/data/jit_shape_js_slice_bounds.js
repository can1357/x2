// `slice` of one-byte strings with every kind of bound (negative, past either end,
// reversed, `undefined`, absent), in loops hot enough to be compiled, then over strings
// that turn two-byte, astral or out of line (shared slices) under the compiled code.
// The expected output is node's.
const text = "Prose with **bold**, _italic_, `code`, [link](https://example.com) words.\n".repeat(6);
const bounds = [[0, 5], [3], [-7], [-7, -2], [10, 3], [-1000, 1000], [500, -500], [undefined, 4], [2, undefined], [0, 0], [], [440, 10000]];
function cut(source, rounds) {
    let total = 0, sample = "";
    for (let i = 0; i < rounds; i++) {
        const [a, b] = bounds[i % bounds.length];
        const piece = bounds[i % bounds.length].length === 0 ? source.slice() :
            bounds[i % bounds.length].length === 1 ? source.slice(a) : source.slice(a, b);
        total += piece.length + (piece.charCodeAt(0) || 0) % 7;
        if (i < bounds.length) sample += JSON.stringify(piece.slice(0, 12)) + ",";
    }
    return `${total} ${sample}`;
}
console.log(cut(text, 4000));
console.log(cut(text.slice(1), 4000));
console.log(cut(text.replace("bold", "b\u00f6ld"), 3000));
console.log(cut(text.replace("bold", "b\u8a9eld"), 3000));
console.log(cut(text.replace("bold", "b\u{1f600}ld"), 3000));
let rest = text;
let steps = 0;
while (rest.length > 0) {
    const nl = rest.indexOf(" ");
    rest = rest.slice(nl < 0 ? rest.length : nl + 1);
    steps++;
}
console.log(steps);
