// Each comparator and the reducer are used once: none has run when the builtin classifies it.
const data = [];
for (let i = 0; i < 4000; i++) data.push((i * 7919) % 4001);
const sorted = data.toSorted((a, b) => a - b);
data.sort((a, b) => b - a);
console.log(sorted[0], sorted[3999], data[0], data[3999], data.reduce((a, b) => a + b, 0));
