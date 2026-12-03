// Window methods whose callbacks have pure bodies, over an array longer than a window body,
// with a fresh closure per call: the loop trace answers them without the calls or the closures.
function run(rows) {
  let total = 0;
  for (let round = 0; round < 400; round++) {
    rows.forEach(() => 0);
    total += rows.map(() => 1).length + rows.filter((x) => x).length;
    total += rows.some((x) => x) ? 1 : 0;
    total += rows.every(() => true) ? 1 : 0;
    total += rows.findIndex((_, i) => i) + rows.findLastIndex((x) => x);
  }
  return total;
}
console.log("pure windows", run(Array.from({ length: 40 }, (_, i) => i % 3)));
