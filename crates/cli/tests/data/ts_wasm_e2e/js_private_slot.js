// RUN: --jit=on --jit-hotloop=4 --gc-verify %s
// STDOUT: ../ok.out

class Source {
    #value;
    constructor(value) { this.#value = value; }
    #read() { return this.#value; }
    get() { return this.#read(); }
    set(value) { this.#value = value; }
    replaceMethod(value) { this.#read = value; }
}
function scan(source) {
    let n=0;
    for(let i=0;i<120;i++) n += source.get();
    return n;
}
const a = new Source(2);
if(scan(a)!==240) throw Error('first');
const b = new Source(3);
if(scan(b)!==360) throw Error('second');
a.set(7);
if(scan(a)!==840) throw Error('replaced');
a.set(() => 41);
if(a.get()()!==41) throw Error('changed tag');
let raised=false;
try { Source.prototype.get.call({}); } catch(e) { raised=e instanceof TypeError; }
if(!raised) throw Error('private read accepted wrong brand');
raised = false;
try { b.replaceMethod(() => 0); } catch(e) { raised=e instanceof TypeError; }
if(!raised || b.get()!==3) throw Error('private method became writable');
console.log('ok');
