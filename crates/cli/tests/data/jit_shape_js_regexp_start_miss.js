// Anchored and sticky searches that fail on their first character, in loops hot enough to be
// compiled: the traces decide those misses themselves. The expected output is node's.
const QUOTE = /^ {0,3}>/;
const ESCAPE = /^\\([!"#$%&'()*+,\-./:;<=>?@[\\\]^_`{|}~])/;
const MATH = / {0,3}(\$\$|\\\[)[ \t]*(\r?\n|$)/y;
const lines = [];
for (let i = 0; i < 64; i++) lines.push(`abcdefgh${i} of plain prose`.slice(i % 3));
let quotes = 0, escapes = 0, maths = 0, resets = 0;
for (let round = 0; round < 2000; round++) {
    const line = lines[round & 63];
    if (QUOTE.test(line)) quotes++;
    if (ESCAPE.exec(line) !== null) escapes++;
    MATH.lastIndex = round % 4;
    if (MATH.exec(line) !== null) maths++;
    if (MATH.lastIndex === 0) resets++;
}
console.log(quotes, escapes, maths, resets);
