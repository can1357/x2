// RUN: %tiers %s
// STDOUT-FILE: weak.bun.out
const gc = globalThis.Bun ? () => Bun.gc(true) : (await import("py:gc")).collect;
let w = new WeakRef({ a: 1 }); gc(); console.log("sync", w.deref());
const kept = { k: 1 }; const w2 = new WeakRef(kept); gc(); console.log("kept", w2.deref() === kept);
const log = [];
const fr = new FinalizationRegistry((h) => { log.push(h); });
(function () { for (let i = 0; i < 5; i++) fr.register({}, "held" + i); })();
const tok = {}; fr.register({}, "tok", tok); console.log("unreg", fr.unregister(tok), fr.unregister(tok));
gc();
console.log("sync log", log.length);
await new Promise((r) => setTimeout(r, 10));
gc();
await new Promise((r) => setTimeout(r, 10));
console.log("later log", log.sort().join());
const t = (f) => { try { console.log(f()); } catch (e) { console.log(e.message); } };
t(() => new FinalizationRegistry(1));
t(() => new WeakRef(1));
t(() => WeakRef(1));
t(() => FinalizationRegistry(() => {}));
const fr2 = new FinalizationRegistry(() => {});
t(() => fr2.register(1, 2));
t(() => { const o = {}; fr2.register(o, o); });
t(() => fr2.register({}, 1, 1));
t(() => fr2.unregister(1));
console.log(fr2.register({}, 1), fr2.unregister({}), String(new WeakRef({})), String(fr2));
console.log(new WeakRef(Symbol("x")).deref().toString());
t(() => new WeakRef(Symbol.for("x")));
class W extends WeakRef { constructor(t) { super(t); this.x = 1; } }
const o = {}; const sw = new W(o); console.log(sw.deref() === o, sw.x, sw instanceof WeakRef);
