//! `structuredClone`: cycles and aliases, prototypes and descriptors, collections, dates,
//! regular expressions, errors, buffers and their views, `DataCloneError`s and transfer.
//! The script runs with the interpreter alone and with the tracing JIT and prints `ok`.

mod support;

use std::path::PathBuf;
use std::process::Command;

const HELPERS: &str = r#"

function assert(condition, label) {
    if (!condition) throw new Error("assertion failed: " + label);
}

function throwsClone(body, label) {
    try {
        body();
    } catch (error) {
        assert(error instanceof DOMException, label + ": a DOMException");
        assert(error.name === "DataCloneError", label + ": named " + error.name);
        assert(error.code === 25, label + ": DATA_CLONE_ERR");
        return;
    }
    throw new Error(label + ": no DataCloneError");
}

"#;

const SCRIPT: &str = r#"
// Primitives come back as themselves.
assert(structuredClone(1.5) === 1.5 && structuredClone("text") === "text", "number, string");
assert(Number.isNaN(structuredClone(NaN)) && structuredClone(10n) === 10n, "NaN, bigint");
assert(structuredClone(null) === null && structuredClone(undefined) === undefined, "null, undefined");
assert(structuredClone(true) === true, "boolean");

// Cycles and aliases keep their shape.
const shared = { tag: "shared" };
const root = { a: shared, b: shared, list: [shared] };
root.self = root;
root.list.push(root.list);
const copy = structuredClone(root);
assert(copy !== root && copy.self === copy, "object cycle");
assert(copy.a === copy.b && copy.a !== shared && copy.a.tag === "shared", "object alias");
assert(Array.isArray(copy.list) && copy.list[0] === copy.a, "alias through an array");
assert(copy.list[1] === copy.list, "array cycle");

// Holes stay holes.
const holes = [1];
holes[3] = 4;
const holesCopy = structuredClone(holes);
assert(holesCopy.length === 4 && !(1 in holesCopy) && !(2 in holesCopy), "holes");
assert(holesCopy[0] === 1 && holesCopy[3] === 4, "elements around holes");

// Prototypes are dropped; getters are read once and become plain data properties.
class Point {
    #secret = 7;
    constructor(x) { this.x = x; }
    get double() { return this.x * 2; }
    secret() { return this.#secret; }
}
const point = structuredClone(new Point(3));
assert(!(point instanceof Point) && Object.getPrototypeOf(point) === Object.prototype, "class prototype");
assert(point.x === 3 && point.double === undefined && Object.keys(point).join() === "x", "class own data");
let reads = 0;
const accessors = {};
Object.defineProperty(accessors, "hidden", { value: 1, enumerable: false });
Object.defineProperty(accessors, "computed", {
    get() { reads++; return 42; },
    enumerable: true,
    configurable: false,
});
const accessorsCopy = structuredClone(accessors);
const descriptor = Object.getOwnPropertyDescriptor(accessorsCopy, "computed");
assert(reads === 1 && descriptor.value === 42, "getter read once");
assert(descriptor.writable && descriptor.enumerable && descriptor.configurable, "plain data property");
assert(!("hidden" in accessorsCopy), "non-enumerable property skipped");
const bare = Object.create(null);
bare.k = 1;
const bareCopy = structuredClone(bare);
assert(Object.getPrototypeOf(bareCopy) === Object.prototype && bareCopy.k === 1, "null prototype");

// Map, Set, Date and RegExp.
const key = { k: 1 };
const map = new Map([[key, key]]);
map.set("self", map);
const set = new Set([key, map]);
const graph = structuredClone({ map, set });
const mapCopy = graph.map;
assert(mapCopy instanceof Map && mapCopy !== map && mapCopy.size === 2, "map");
const [keyCopy] = mapCopy.keys();
assert(keyCopy !== key && keyCopy.k === 1 && mapCopy.get(keyCopy) === keyCopy, "map entry alias");
assert(mapCopy.get("self") === mapCopy, "map cycle");
assert(graph.set instanceof Set && graph.set.size === 2, "set");
assert(graph.set.has(keyCopy) && graph.set.has(mapCopy), "set shares the map's clones");
const date = new Date(1234567890123);
const dateCopy = structuredClone(date);
assert(dateCopy instanceof Date && dateCopy !== date && dateCopy.getTime() === 1234567890123, "date");
const pattern = /a+b/gi;
const patternCopy = structuredClone(pattern);
assert(patternCopy instanceof RegExp && patternCopy !== pattern, "regexp");
assert(patternCopy.source === "a+b" && patternCopy.flags === "gi" && patternCopy.test("xAAB"), "regexp source and flags");

// Errors.
const error = new RangeError("bad", { cause: shared });
const errorCopy = structuredClone(error);
assert(errorCopy instanceof RangeError && errorCopy !== error, "error class");
assert(errorCopy.message === "bad" && errorCopy.name === "RangeError", "error message and name");
assert(errorCopy.cause !== shared && errorCopy.cause.tag === "shared", "error cause");
const domCopy = structuredClone(new DOMException("stop", "AbortError"));
assert(domCopy instanceof DOMException && domCopy.name === "AbortError", "DOMException name");
assert(domCopy.message === "stop" && domCopy.code === 20, "DOMException message and code");

// Buffers and their views: views share the clone of their buffer and keep their geometry.
const buffer = new ArrayBuffer(16);
const bytes = new Uint8Array(buffer, 4, 8);
const words = new Uint16Array(buffer, 2, 3);
const view = new DataView(buffer, 1, 4);
bytes[0] = 0xab;
const views = structuredClone({ bytes, words, view, buffer });
assert(views.buffer !== buffer && views.buffer.byteLength === 16, "buffer copied");
assert(views.bytes.buffer === views.buffer && views.words.buffer === views.buffer, "typed arrays share the buffer");
assert(views.view.buffer === views.buffer, "DataView shares the buffer");
assert(views.bytes instanceof Uint8Array && views.bytes.byteOffset === 4 && views.bytes.length === 8, "Uint8Array geometry");
assert(views.bytes[0] === 0xab, "bytes copied");
assert(views.words instanceof Uint16Array && views.words.byteOffset === 2 && views.words.length === 3, "Uint16Array geometry");
assert(views.view instanceof DataView && views.view.byteOffset === 1 && views.view.byteLength === 4, "DataView geometry");
assert(views.view.getUint8(3) === 0xab, "DataView bytes");
views.bytes[1] = 7;
assert(bytes[1] === 0, "clone is independent");
const floats = structuredClone(new Float64Array([1.5, -2]));
assert(floats instanceof Float64Array && floats.length === 2 && floats[0] === 1.5 && floats[1] === -2, "Float64Array");
const growable = new ArrayBuffer(4, { maxByteLength: 12 });
const tracking = structuredClone(new Uint8Array(growable));
assert(tracking.buffer.resizable && tracking.buffer.maxByteLength === 12, "resizable buffer");
tracking.buffer.resize(8);
assert(tracking.length === 8, "length-tracking view");
const movedTracking = structuredClone(tracking, { transfer: [tracking.buffer] });
assert(tracking.length === 0 && tracking.buffer.maxByteLength === 0, "resizable transfer detached the source");
assert(movedTracking.length === 8 && movedTracking.buffer.maxByteLength === 12, "transfer keeps reserved capacity");
movedTracking.buffer.resize(12);
assert(movedTracking.length === 12, "transferred view tracks growth up to the original maximum");
const fixed = movedTracking.buffer.transferToFixedLength(2);
assert(!fixed.resizable && fixed.byteLength === 2 && fixed.maxByteLength === 2, "fixed transfer drops reserved capacity");

// Uncloneable values.
throwsClone(() => structuredClone(() => 1), "function");
throwsClone(() => structuredClone({ nested: { method() {} } }), "nested method");
throwsClone(() => structuredClone(Symbol("s")), "symbol");
throwsClone(() => structuredClone([Symbol.iterator]), "symbol in an array");
throwsClone(() => structuredClone(new WeakMap()), "WeakMap");
throwsClone(() => structuredClone(Promise.resolve(1)), "Promise");
const gone = new ArrayBuffer(4);
gone.transfer();
throwsClone(() => structuredClone(gone), "detached buffer");
const goneView = new Uint8Array(8);
goneView.buffer.transfer();
throwsClone(() => structuredClone(goneView), "view of a detached buffer");

// Transfer moves the bytes and detaches the source, also when the value does not reach it.
const source = new ArrayBuffer(8);
const sourceBytes = new Uint8Array(source);
sourceBytes[2] = 9;
const moved = structuredClone({ sourceBytes, source }, { transfer: [source] });
assert(source.detached && source.byteLength === 0, "source detached");
assert(moved.source.byteLength === 8 && moved.sourceBytes.buffer === moved.source, "transferred buffer");
assert(moved.sourceBytes[2] === 9 && moved.sourceBytes.length === 8, "view over the transferred buffer");
const direct = new ArrayBuffer(3);
const directCopy = structuredClone(direct, { transfer: [direct] });
assert(direct.detached && directCopy.byteLength === 3 && !directCopy.detached, "direct transfer");
const unrelated = new ArrayBuffer(2);
assert(structuredClone(5, { transfer: [unrelated] }) === 5 && unrelated.detached, "unreached transfer");

// A failed clone detaches nothing.
const kept = new ArrayBuffer(2);
throwsClone(() => structuredClone({ kept, f() {} }, { transfer: [kept] }), "serialization failure");
throwsClone(() => structuredClone(1, { transfer: [kept, kept] }), "duplicate transfer");
throwsClone(() => structuredClone(1, { transfer: [kept, {}] }), "non-transferable");
throwsClone(() => structuredClone(1, { transfer: [kept, gone] }), "detached transfer");
assert(!kept.detached && kept.byteLength === 2, "failed clones keep the buffer");
const late = new ArrayBuffer(2);
throwsClone(
    () => structuredClone({ get x() { late.transfer(); return 1; } }, { transfer: [late] }),
    "detached during serialization",
);
let sequenceError = false;
try {
    structuredClone(1, { transfer: 5 });
} catch (failure) {
    sequenceError = failure instanceof TypeError;
}
assert(sequenceError, "transfer must be a sequence");

console.log("ok");
"#;

#[cfg(any(target_os = "macos", target_os = "linux"))]
const PORT_SCRIPT: &str = r#"
import { MessageChannel, MessagePort, receiveMessageOnPort } from "node:worker_threads";
import { serialize, deserialize } from "internal:serialize";

// JSC MessagePortReference (20) names an index in the accompanying list, not a process
// channel id or an object pool entry. The same ports may occur in a different payload order.
const left = new MessageChannel();
const right = new MessageChannel();
const carried = { shared: [], transfer: [], ports: [right.port1, left.port1] };
const wire = serialize(left.port1, carried);
assert(Array.from(wire).join() === "14,0,0,0,20,1,0,0,0", "port wire tag and index");
const nested = serialize([left.port1, [right.port1, left.port1]], carried);
const payload = deserialize(nested, { shared: [], transfer: [], ports: [right.port2, left.port2] });
assert(payload[0] === left.port2 && payload[1][0] === right.port2 && payload[1][1] === payload[0],
    "decode only the carried capabilities, preserving aliases");
throwsClone(() => serialize({ nested: left.port1 }), "raw serialize never copies a port");
throwsClone(() => serialize(left.port2, carried), "unlisted wire port");
function malformedPort(bytes, sidecar) {
    try { deserialize(bytes, sidecar); }
    catch (e) {
        assert(e instanceof TypeError && e.message === "Unable to deserialize data.", "invalid port reference: " + e);
        return;
    }
    throw new Error("accepted invalid port reference");
}
malformedPort(wire, undefined);
malformedPort(wire, { shared: [], transfer: [], ports: [left.port1] });
malformedPort(wire, { shared: [], transfer: [], ports: [left.port1, Object.create(MessagePort.prototype)] });
malformedPort(wire.subarray(0, 8), carried);
malformedPort(new Uint8Array([14,0,0,0,23,0,0,0,0]), { shared: [], transfer: [left.port1] });

// Failed mixed transfers move neither resource, even when getters invalidate a later entry.
const buf = new ArrayBuffer(4);
new Uint8Array(buf)[1] = 71;
throwsClone(() => structuredClone({ nested: left.port1 }), "unlisted global port");
throwsClone(() => structuredClone(5, { transfer: [buf, left.port1, left.port1] }), "duplicate port");
throwsClone(() => structuredClone({ f() {} }, { transfer: [left.port1, buf] }), "clone failure with port");
const lateBuf = new ArrayBuffer(1);
throwsClone(() => structuredClone({ get x() { lateBuf.transfer(); } }, { transfer: [left.port1, lateBuf] }),
    "late invalid buffer does not move port");
let replacement;
throwsClone(() => structuredClone({
    get x() { replacement = structuredClone(right.port1, { transfer: [right.port1] }); }
}, { transfer: [buf, left.port1, right.port1] }), "late invalid port does not move earlier entries");
assert(!buf.detached && replacement instanceof MessagePort, "outer transfer leaves buffer attached");
left.port2.postMessage("queued before move");
replacement.postMessage("other channel");
const movedPorts = structuredClone({ left: left.port1, buf, right: replacement, again: [left.port1] },
    { transfer: [replacement, buf, left.port1] });
assert(buf.detached && new Uint8Array(movedPorts.buf)[1] === 71, "mixed buffer moved");
assert(movedPorts.left !== left.port1 && movedPorts.left === movedPorts.again[0], "new port and stable aliases");
assert(receiveMessageOnPort(movedPorts.left).message === "queued before move", "queued messages follow port");
movedPorts.left.postMessage("left");
movedPorts.right.postMessage("right");
assert(receiveMessageOnPort(left.port2).message === "left", "first channel still connected");
assert(receiveMessageOnPort(right.port2).message === "other channel", "old port was usable before move");
assert(receiveMessageOnPort(right.port2).message === "right", "second channel still connected");
throwsClone(() => structuredClone(0, { transfer: [left.port1] }), "moved source is detached");
movedPorts.left.close();
movedPorts.right.close();
left.port2.close();
right.port2.close();
console.log("ok");
"#;

/// A fresh directory holding the script, removed on drop.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn check(name: &str, body: &str) {
    let dir = std::env::temp_dir().join(format!("x2_structured_clone_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create the scratch directory");
    let scratch = Scratch(dir);
    let script = scratch.0.join("clone.js");
    std::fs::write(&script, [HELPERS, body].concat()).expect("write the script");
    for flags in [&["--jit=off", "--baseline=off"][..], &["--jit=on", "--jit-hotloop=4"][..]] {
        let output = Command::new(support::x2())
            .args(flags)
            .arg(&script)
            .current_dir(&scratch.0)
            .env("PYTHONHASHSEED", "0")
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .output()
            .expect("run x2");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.lines().last() == Some("ok"),
            "x2 {flags:?} failed ({:?})\nstdout:\n{stdout}\nstderr:\n{stderr}",
            output.status
        );
    }
}

#[test]
fn structured_clone_semantics() {
    check("plain", SCRIPT);
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn message_port_transfers() {
    check("ports", PORT_SCRIPT);
}
