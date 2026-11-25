// Oracle: node and x2 print the same stdout. Check prototypes, view vs copy, and codec tails.
import { Buffer } from 'node:buffer';
const backing = new ArrayBuffer(6);
const view = Buffer.from(backing, 2, 2);
view.set([251, 255]);
const copy = Buffer.from(view);
view[1] = 0;
console.log(view.buffer === backing, view.byteOffset, copy.toString('base64'), copy.toString('base64url'));
for (const buf of [view, copy, Buffer.alloc(1), Buffer.allocUnsafe(1), Buffer.from('A\ud800')]) {
    console.log(Object.getPrototypeOf(buf) === Buffer.prototype, buf instanceof Uint8Array);
}
console.log(Buffer.from('A\ud800').toString('hex'), copy.toString('base64', 0, 1), copy.toString('base64', 2));
