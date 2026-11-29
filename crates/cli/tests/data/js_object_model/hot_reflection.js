// RUN: --jit=off --baseline=off %s
// RUN: --baseline=always %s
// RUN: --jit=on --jit-hotloop=4 %s
// STDOUT: true/true/3/x/1/0
// STDOUT: true/true/8//2/1
// STDOUT: false/false///1/0
// STDOUT: true/true/9//0/0
// STDOUT: false/true/8//2/1
// STDOUT: true
// STDOUT: false
// STDOUT: 17
const p = {x: 3}, a = [4], hop = Object.prototype.hasOwnProperty;
function read(o, k) {
    const d = Object.getOwnPropertyDescriptor(o,k);
    return [hop.call(o,k), Object.hasOwn(o,k), d && d.value, Object.keys(o).join(),
        Reflect.ownKeys(o).length, Object.getOwnPropertySymbols(o).length].join('/');
}
class Row { x = 3; }
const row = new Row(), protoObject = Object.assign(Object.create({parent:1}), {x:3});
for (const object of [row, protoObject]) {
    for (let i=0; i<200; i++) {
        if (read(object, 'x') !== 'true/true/3/x/1/0') throw Error('own fields');
    }
    Object.defineProperty(object, 'x', {get(){ return 4; }, enumerable:false});
    if (read(object, 'x') !== 'true/true///1/0') throw Error('reconfigured fields');
}
for (let i=0; i<200; i++) read(p,'x');
console.log(read(p,'x'));
p.x = 8; p[Symbol('s')] = 7;
Object.defineProperty(p,'x',{enumerable:false});
console.log(read(p,'x'));
for (let i=0; i<200; i++) read(a,'0');
delete a[0]; console.log(read(a,'0'));
const proxy = new Proxy({}, {getOwnPropertyDescriptor() {
    return {value: 9, enumerable: true, configurable: true};
}});
console.log(read(proxy,'x'));
hop.call = () => false; console.log(read(p,'x')); delete hop.call;
function test(o) { return o instanceof Map; }
const child = Object.create(null);
for(let i=0;i<200;i++) test(child);
Object.setPrototypeOf(child, Map.prototype); console.log(test(child));
Object.defineProperty(Map,Symbol.hasInstance,{value:()=>false, configurable:true});
console.log(test(child)); delete Map[Symbol.hasInstance];
function globalRead() { return globalThis['Map']; }
for(let i=0;i<200;i++) globalRead();
const saved = Object.getOwnPropertyDescriptor(globalThis,'Map');
Object.defineProperty(globalThis,'Map',{get(){return 17}, configurable:true});
console.log(globalRead()); Object.defineProperty(globalThis,'Map',saved);
