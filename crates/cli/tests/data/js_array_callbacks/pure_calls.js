// Builtins answering callbacks with pure bodies (window methods over an array longer than a
// window body, `reduce`, `flatMap`, `Array.from` and typed array methods), each with a fresh
// closure per call: the loop trace answers them without the calls or the closures.
function run(rows, bytes) {
  let total = 0;
  for (let round = 0; round < 400; round++) {
    rows.forEach(() => 0);
    total += rows.map(() => 1).length + rows.filter((x) => x).length;
    total += rows.some((x) => x) ? 1 : 0;
    total += rows.every(() => true) ? 1 : 0;
    total += rows.findIndex((_, i) => i) + rows.findLastIndex((x) => x);
    total += rows.reduce((acc, x) => x, 0) + rows.reduceRight((acc, x, i) => i);
    total += rows.flatMap((x) => x).length + Array.from(rows, (_, i) => i).length;
    bytes.forEach(() => 0);
    total += bytes.map((x) => x).length + bytes.filter((x) => x).length + bytes.reduce(() => 2);
    total += bytes.findIndex((x) => x) + (bytes.some((x) => x) ? 1 : 0);
  }
  return total;
}
console.log("pure calls", run(Array.from({ length: 40 }, (_, i) => i % 3), new Int8Array(40).fill(1)));
