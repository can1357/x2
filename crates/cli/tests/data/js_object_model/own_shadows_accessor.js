// RUN: %tiers %s
// STDOUT: 100 100
// STDOUT: 3 3 3 v 300 100
// STDOUT: 4 0 400
// STDOUT: 1 0 100
// STDOUT: 1 1
// STDOUT: 6 600
// STDOUT: 8 800
// An own data property defined on an instance shadows a class accessor of the same name
// (a Python data descriptor), in hot reads too; assignments then update it instead of
// calling the setter, and deleting it brings the accessor back.
let sets = 0;
class Box {
    get v() { return 1; }
    set v(x) { sets++; }
}
class Sub extends Box {}
class ReadOnly { get v() { return 2; } }
const plain = (value) => ({ value, writable: true, enumerable: true, configurable: true });
function sum(o, n) {
    let total = 0;
    for (let i = 0; i < n; i++) total += o.v;
    return total;
}

const box = new Box();
const other = new Box();
console.log(sum(box, 100), sum(other, 100));
Object.defineProperty(box, "v", plain(3));
console.log(box.v, box["v"], Reflect.get(box, "v"), Object.keys(box).join(), sum(box, 100), sum(other, 100));
box.v = 4;
console.log(box.v, sets, sum(box, 100));
delete box.v;
console.log(box.v, Object.keys(box).length, sum(box, 100));
box.v = 5;
console.log(box.v, sets);

const sub = new Sub();
Object.defineProperty(sub, "v", plain(6));
console.log(sub.v, sum(sub, 100));

const read = new ReadOnly();
Object.defineProperty(read, "v", plain(7));
read.v = 8;
console.log(read.v, sum(read, 100));
