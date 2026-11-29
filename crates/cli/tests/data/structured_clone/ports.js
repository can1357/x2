// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --jit-hotloop=4 %s
// STDOUT: ../ok.out
// ONLY: macos linux
const { assert, throwsClone } = require("./helpers.js");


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
