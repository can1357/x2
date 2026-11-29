// RUN: %s
// STDOUT-FILE: ns.out
// UNSET: NODE_ENV
import * as ns from "./a.mjs";
import * as nb from "./b.mjs";
import { x, inc } from "./a.mjs";
import d from "./a.mjs";
const j = (v) => JSON.stringify(v);
console.log(j(Object.keys(ns)), j(Object.keys(nb)));
console.log(Object.prototype.toString.call(ns), ns[Symbol.toStringTag], Object.getPrototypeOf(ns) === null);
inc();
console.log(x, ns.x, nb.x, nb.y, nb.z, nb.nsA.x, nb.nsA === ns, d);
console.log(Reflect.ownKeys(ns).length, Object.isExtensible(ns), Object.isSealed(ns), Object.isFrozen(ns));
console.log(j(ns), j({ ...nb }));
console.log(j(Object.getOwnPropertyDescriptor(ns, "x")));
try { ns.x = 5; } catch (e) { console.log(e.name); }
try { ns.nope = 5; } catch (e) { console.log(e.name); }
try { delete ns.x; } catch (e) { console.log(e.name); }
console.log(Reflect.set(ns, "x", 1), Reflect.deleteProperty(ns, "nope"), "x" in ns, "hidden" in ns, ns.hidden);
console.log(require("util").types.isModuleNamespaceObject(ns), require("util").types.isModuleNamespaceObject({}));
for (const k in nb) console.log("key", k);
