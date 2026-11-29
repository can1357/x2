// RUN: %s
// STDOUT: iterator_subclass.out

class Once extends Iterator {
    next() { return { value: "first", done: false }; }
}
const it = new Once();
console.log(it instanceof Once, it[Symbol.iterator]() === it, it.next().value);
try { new Iterator(); } catch (e) { console.log(e.name); }
const words = new Intl.Segmenter().segment("x👩‍👩‍👦e\u0301");
for (const {index, segment} of words) console.log(index, segment.length);
