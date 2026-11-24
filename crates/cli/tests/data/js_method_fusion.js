function check(ok, message) { if (!ok) throw new Error(message); }

export function get(receiver, key) { return receiver.get(key); }
export function has(receiver, key) { return receiver.has(key); }
export function tail(text, start) { return text.slice(start, 3); }
export function repeat(text, count) { return text.repeat(count); }
export function append(array, value) { return array.push(value); }
export function read(receiver, key) { return receiver.read(key, 2); }
export function zero(receiver) { return receiver.zero(); }
function evaluated(receiver, arg) { return receiver.read(arg(), 2); }
export function makeReader() {
    return {base: 20, read(a, b) { return this.base + a + b; }, zero() { return this.base; }};
}
export function replace(reader) { reader.read = () => 99; }

export function exercise() {
    const map = new Map();
    map.set("x", 17);
    const set = new Set(["x"]);
    const array = [];
    const r = makeReader();
    for (let i = 0; i < 32; i++) {
        check(get(map, "x") === 17 && has(set, "x"), "collection receiver/key");
        check(tail("abcd", 1) === "bc", "literal plus local");
        check(append(array, i) === i + 1 && array[i] === i, "native result and grow");
        check(read(r, 3) === 25 && zero(r) === 20, "user method window");
        check(evaluated(r, () => 3) === 25, "computed argument");
    }
    // A native call site's guard can miss even though the lookup succeeded.
    const oldSlice = String.prototype.slice;
    String.prototype.slice = function (a, b) { return a + b; };
    try { check(tail("abcd", 1) === 4, "prototype replacement"); }
    finally { String.prototype.slice = oldSlice; }
    check(tail("abcd", 1) === "bc", "restored native");

    // Overwriting a value need not change the receiver's shape. The old value was
    // already read for this call; a second lookup sees the replacement.
    check(evaluated(r, () => { replace(r); return 4; }) === 26, "late lookup");
    check(read(r, 1) === 99, "live own slot / arrow receiver");
    let log = "";
    const getter = {get read() {
        log += "g";
        return function (a, b) { log += this === getter ? "t" : "!"; return a + b; };
    }};
    check(evaluated(getter, () => { log += "a"; return 4; }) === 6 && log === "gat", "getter order");
    const proxy = new Proxy({}, {get(target, key, receiver) {
        check(key === "read" && receiver === proxy, "proxy lookup"); log += "p";
        return function () { log += this === proxy ? "t" : "!"; return 1; };
    }});
    check(evaluated(proxy, () => { log += "a"; return 0; }) === 1 && log === "gatpat", "proxy order");
    let caught = false;
    try { evaluated(getter, () => { log += "a"; throw 41; }); }
    catch (e) { caught = e === 41; }
    check(caught && log === "gatpatga", "throw during argument");
    caught = false;
    try { evaluated({get read() { throw 42; }}, () => { log += "!"; }); }
    catch (e) { caught = e === 42; }
    check(caught && log === "gatpatga", "throw before argument");
    caught = false;
    r.read = 10;
    try { evaluated(r, () => { log += "a"; return 3; }); }
    catch (e) { caught = true; }
    check(caught && log === "gatpatgaa", "non-callable still evaluates args");
    return "ok";
}
