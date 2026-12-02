// A map whose callback inlines to nothing that can exit (`(_, index) => index`): its kernel's
// loop has no exit inside the callback, and still counts as covering it.
function project(rows) {
  return rows.map((_, index) => index);
}
function main() {
  const rows = Array.from({ length: 50 }, (_, i) => `row ${i}`);
  let total = 0;
  for (let round = 0; round < 400; round++) total += project(rows)[round % 50];
  console.log("trivial kernel", total);
}
main();
