// A map whose callback inlines to nothing that can exit (a register move; `(_, index) => index`
// itself is filled without calls): its kernel's loop has no exit inside the callback, and
// still counts as covering it.
function project(rows) {
  return rows.map((_, index) => { const i = index; return i; });
}
function main() {
  const rows = Array.from({ length: 50 }, (_, i) => `row ${i}`);
  let total = 0;
  for (let round = 0; round < 400; round++) total += project(rows)[round % 50];
  console.log("trivial kernel", total);
}
main();
