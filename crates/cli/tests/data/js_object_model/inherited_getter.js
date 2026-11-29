// RUN: --jit=off --baseline=off %s
// RUN: --baseline=always %s
// RUN: --jit=on --jit-hotloop=4 %s
// STDOUT: 600 200
// STDOUT: closed 201
// STDOUT: 140 201
// STDOUT: 100 201
let reads = 0;
class Counter {
    get count() {
        reads++;
        if (this.fail) throw new Error("closed");
        return this.value;
    }
}
class Channel extends Counter { value = 3; fail = false; }
const channel = new Channel();
function sample(n) {
    let total = 0;
    for (let i = 0; i < n; i++) total += channel.count;
    return total;
}
console.log(sample(200), reads);
channel.fail = true;
try { sample(1); } catch (e) { console.log(e.message, reads); }
Object.defineProperty(channel, "count", { value: 7, configurable: true });
console.log(sample(20), reads);
delete channel.count;
Object.setPrototypeOf(Channel.prototype, { get count() { return this.value + 2; } });
console.log(sample(20), reads);
