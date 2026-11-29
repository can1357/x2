// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s
// RUN: --jit=off --baseline=always %s
// RUN: --jit=on --baseline=off --jit-stress %s
// RUN: --jit=off --baseline=off --deopt-stress %s
// RUN: --jit=off --baseline=off --driver=match %s
// RUN: --jit=off --baseline=off --gc-stress %s
// STDOUT-FILE: jit_shape_js_property_sites.js.out

'use strict';
// Named property sites on class instances, object literals and builtin receivers: every case
// warms a load, store or method-call site, then changes what the site must see (descriptors,
// integrity levels, deletion, prototype and method replacement, shadowing, other classes and
// other kinds of receiver at the same site, allocation churn after a method is replaced).
// The expected output is node's.
const out = [];
function log(...a) { out.push(a.map(String).join(' ')); }

// One site, one kind of change at a time.
(function warmThenChange() {
    function warm(f, ...a) { let r; for (let i = 0; i < 200; i++) r = f(...a); return r; }
    function section(f) { try { f(); } catch (e) { log('section threw', e.constructor.name); } }
    function tryit(f) { try { return f(); } catch (e) { return e.constructor.name; } }

    class P { constructor() { this.x = 1; this.y = 2; } get g() { return this.x + 100; } m() { return 'm' + this.x; } }
    class Q extends P { constructor() { super(); this.z = 3; } m() { return 'q' + this.z; } }
    class R { constructor(flip) { if (flip) { this.y = 20; this.x = 10; } else { this.x = 10; this.y = 20; } } m() { return 'r'; } }

    const getX = o => o.x;
    const getY = o => o.y;
    const setX = (o, v) => { o.x = v; return o.x; };
    const callM = o => o.m();
    const getG = o => o.g;
    const getLen = o => o.length;

    // 1. accessor replaces a data property on a warm instance
    section(() => { const p = new P(); log('1a', warm(getX, p)); Object.defineProperty(p, 'x', { get() { return 'acc'; }, configurable: true }); log('1b', getX(p), warm(getX, p));
      const q = new P(); log('1c', getX(q)); let seen; Object.defineProperty(q, 'x', { set(v) { seen = v; }, get() { return 'g'; }, configurable: true }); log('1d', setX(q, 5), seen, warm(setX, q, 6), seen); });
    // 2. defineProperty data -> non-writable, non-enumerable
    section(() => { const p = new P(); warm(setX, p, 2); Object.defineProperty(p, 'x', { value: 7, writable: false }); log('2a', setX(p, 9), warm(setX, p, 10), p.x);
      log('2b', tryit(() => { 'use strict'; p.x = 11; return p.x; })); });
    // 3. delete and re-add (order and slot change)
    section(() => { const p = new P(); warm(getX, p); warm(getY, p); delete p.x; log('3a', getX(p), getY(p), Object.keys(p).join()); p.x = 'again'; log('3b', getX(p), getY(p), Object.keys(p).join(), warm(getX, p), warm(getY, p));
      const p2 = new P(); log('3c', getX(p2), getY(p2)); });
    // 4. frozen / sealed / non-extensible
    section(() => { const p = new P(); warm(setX, p, 1); Object.freeze(p); log('4a', setX(p, 2), warm(setX, p, 3), Object.isFrozen(p));
      const s = new P(); warm(setX, s, 1); Object.seal(s); log('4b', setX(s, 2), tryit(() => { s.w = 1; return s.w; }), delete s.x, s.x);
      const n = new P(); Object.preventExtensions(n); const setW = (o, v) => { o.w = v; return o.w; }; const m = new P(); warm(setW, m, 1); log('4c', setW(n, 5), 'w' in n, setX(n, 8));
      log('4d', tryit(() => { 'use strict'; const f = Object.freeze(new P()); f.x = 3; return f.x; })); });
    // 5. prototype mutation
    section(() => { const p = new P(); log('5a', warm(callM, p)); P.prototype.m = function () { return 'new' + this.x; }; log('5b', callM(p), warm(callM, p));
      p.m = function () { return 'own'; }; log('5c', callM(p), warm(callM, p)); delete p.m; log('5d', callM(p), warm(callM, p));
      const q = new Q(); log('5e', warm(callM, q)); delete Q.prototype.m; log('5f', callM(q), warm(callM, q)); });
    section(() => { const r = new P(); warm(getG, r); Object.defineProperty(P.prototype, 'g', { get() { return 'g2'; }, configurable: true }); log('5h', getG(r), warm(getG, r)); });
    section(() => { Object.defineProperty(P.prototype, 'x', { get() { return 'protoX'; }, set(v) { log('setter', v); }, configurable: true }); const fresh = new P(); log('5i', getX(fresh), setX(fresh, 4)); delete P.prototype.x; });
    // 6. polymorphic / megamorphic at one site
    section(() => { const shapes = [new P(), new Q(), new R(false), new R(true), { x: 'lit', y: 'l2' }, { y: 0, x: 'lit2' }, [1, 2], function f() {}, new Map(), 'str', 5, true, Symbol('s'), 10n, Object.create(null), Object.create({ x: 'inh' })];
      shapes[6].x = 'arr'; shapes[7].x = 'fn'; shapes[8].x = 'map';
      for (let round = 0; round < 3; round++) { const row = []; for (const s of shapes) { for (let i = 0; i < 40; i++) getX(s); row.push(String(getX(s))); } log('6a', row.join()); }
      const row = []; for (const s of shapes) if (typeof s === 'object' || typeof s === 'function') row.push(tryit(() => String(setX(s, 'w')))); log('6b', row.join());
      const row2 = []; for (const s of shapes) row2.push(tryit(() => String(callM(s)))); log('6c', row2.join()); });
    // 7. primitive and nullish receivers
    section(() => { log('7a', tryit(() => getX(null)), '|', tryit(() => getX(undefined)), '|', tryit(() => setX(null, 1)), '|', tryit(() => setX(undefined, 1)), '|', tryit(() => callM(null)), '|', tryit(() => callM(undefined)), '|', tryit(() => callM(1)), '|', tryit(() => callM({})));
      const p = new P(); warm(getX, p); warm(setX, p, 1); warm(callM, p);
      log('7b', tryit(() => getX(null)), '|', tryit(() => getX(undefined)), '|', tryit(() => setX(null, 1)), '|', tryit(() => callM(undefined)), '|', tryit(() => callM(3)), '|', getX(3), getX('s'), getLen('héllo'), getLen([1, 2, 3]), getLen({ length: 'own' }), getLen(new P()));
      Number.prototype.x = 'numx'; String.prototype.m = function () { return 'strm' + this; }; log('7c', getX(3), callM('s')); delete Number.prototype.x; delete String.prototype.m; });
    // 8. proxies
    section(() => { const p = new P(); warm(getX, p); warm(setX, p, 1); warm(callM, p); const seen = [];
      const px = new Proxy(p, { get(t, k, r) { seen.push('get:' + String(k)); return Reflect.get(t, k, r); }, set(t, k, v, r) { seen.push('set:' + String(k)); return Reflect.set(t, k, v, r); } });
      log('8a', getX(px), setX(px, 3), callM(px), seen.join()); log('8b', warm(getX, px), seen.length); });
    // 9. symbol and numeric-string keys
    section(() => { const s = Symbol('k'); class S { constructor() { this[s] = 'sym'; this['1'] = 'one'; this['01'] = 'zero-one'; this.x = 'x'; } }
      const o = new S(); const g1 = o => o[1]; const gs = o => o[s]; const g01 = o => o['01'];
      log('9a', warm(g1, o), warm(gs, o), warm(g01, o), Object.keys(o).join(), warm(getX, o)); o[s] = 'sym2'; o[1] = 'one2'; log('9b', gs(o), g1(o), getX(o)); });
    // 10. setter on the prototype chain
    section(() => { class A { set v(x) { this._v = x * 2; } get v() { return this._v; } } class B extends A { constructor() { super(); this.w = 0; } }
      const setV = (o, x) => { o.v = x; return o._v; }; const b = new B(); log('10a', warm(setV, b, 2), b._v); Object.defineProperty(b, 'v', { value: 'own', writable: true, configurable: true }); log('10b', setV(b, 5), b.v);
      const c = new B(); log('10c', setV(c, 7)); Object.defineProperty(A.prototype, 'w', { set(x) { this._w = 'trap' + x; }, configurable: true }); const setW = (o, x) => { o.w = x; return o.w; }; const d = new B(); log('10d', warm(setW, d, 1), d._w); });
    // 11. subclass instances with extra fields; fields added in a different order
    section(() => { const row = []; for (const o of [new P(), new Q(), new R(false), new R(true)]) { row.push(warm(getX, o), warm(getY, o), warm(setX, o, 'n'), warm(callM, o)); } log('11a', row.join());
      const a = new R(false), b = new R(true); for (let i = 0; i < 300; i++) { getX(i & 1 ? a : b); getY(i & 1 ? b : a); } log('11b', getX(a), getX(b), getY(a), getY(b), Object.keys(a).join(), Object.keys(b).join());
      const late = new P(); late.extra1 = 1; late.extra2 = 2; late.extra3 = 3; late.extra4 = 4; late.extra5 = 5; late.extra6 = 6; late.extra7 = 7; late.extra8 = 8; late.extra9 = 9; const ge = o => o.extra9; log('11c', warm(ge, late), warm(getX, late), warm(setX, late, 'late'), warm(callM, late), ge(new P())); });
    // 12. method call staging: the callee is fixed before arguments
    section(() => { class T { constructor() { this.n = 0; } add(k) { this.n += k; return this.n; } } const t = new T(); const add = (o, k) => o.add(k); log('12a', warm(add, t, 1));
      const swap = o => o.add((T.prototype.add = function (k) { return 'swapped' + k; }, 5)); log('12b', swap(t), add(t, 2), warm(add, t, 3));
      t.add = k => 'own' + k; log('12c', add(t, 1)); t.add = 7; log('12d', tryit(() => add(t, 1))); delete t.add; delete T.prototype.add; log('12e', tryit(() => add(t, 1))); });
    // 13. class statics, arrays, functions, object literals through warm sites then changed
    section(() => { class K { static s = 1; static sm() { return 'sm'; } } const gs = o => o.s; const cs = o => o.sm(); log('13a', warm(gs, K), warm(cs, K)); K.s = 2; K.sm = () => 'sm2'; log('13b', gs(K), cs(K));
      const lit = { x: 1, y: 2 }; warm(getX, lit); Object.defineProperty(lit, 'x', { get() { return 'litacc'; } }); log('13c', getX(lit), warm(getX, lit)); const lit2 = { x: 1, y: 2 }; log('13d', getX(lit2));
      const arr = [1, 2, 3]; log('13e', warm(getLen, arr)); arr.length = 1; log('13f', getLen(arr)); arr.push(4, 5); log('13g', getLen(arr)); });
})();

// Fields and methods read through the site's own record: instance fields, literal fields,
// type methods, and sites that see several classes.
(function sitesAcrossShapes() {
    function warm(f, ...a) { let r; for (let i = 0; i < 300; i++) r = f(...a); return r; }
    function tryit(f) { try { return f(); } catch (e) { return e.constructor.name; } }
    function section(name, f) { try { f(); } catch (e) { log(name, 'threw', e.constructor.name); } }
    function churn(n) { let keep = []; for (let i = 0; i < n; i++) { keep.push({ i, s: 'x' + i, a: [i] }); if (keep.length > 500) keep = []; } return keep.length; }

    const getX = o => o.x;
    const getY = o => o.y;
    const setX = (o, v) => { o.x = v; return o.x; };
    const setY = (o, v) => { o.y = v; };
    const callM = (o, a) => o.m(a);
    const call0 = o => o.m();

    section('L1', () => { // literal field writes through a warm site
      const a = { x: 1, y: 2 }; log('L1a', warm(setX, a, 5), a.x, a.y);
      const b = { x: 1, y: 2 }; log('L1b', setX(b, 'b'), b.x, a.x);
      const c = { y: 2, x: 1 }; log('L1c', setX(c, 'c'), Object.keys(c).join(), c.y);
      const d = { x: 1, y: 2, z: 3 }; log('L1d', setX(d, 'd'), d.z, Object.keys(d).join());
      const e = { x: 1 }; log('L1e', setX(e, 'e'), Object.keys(e).join());
      const f = {}; log('L1f', setX(f, 'f'), Object.keys(f).join());
      log('L1g', warm(setX, a, { heap: 1 }).heap, setX(a, [1, 2]).length, setX(a, 'str'), setX(a, 1.5), setX(a, null), setX(a, undefined));
    });
    section('L2', () => { // integrity and descriptors on a literal after the store site is warm
      const a = { x: 1, y: 2 }; warm(setX, a, 5);
      const fr = Object.freeze({ x: 1, y: 2 }); log('L2a', tryit(() => setX(fr, 9)), fr.x);
      const nw = { x: 1, y: 2 }; Object.defineProperty(nw, 'x', { writable: false }); log('L2b', tryit(() => setX(nw, 9)), nw.x);
      let seen = 'none'; const acc = { x: 1, y: 2 }; Object.defineProperty(acc, 'x', { get() { return 'got'; }, set(v) { seen = v; }, configurable: true }); log('L2c', setX(acc, 9), seen);
      const sl = Object.seal({ x: 1, y: 2 }); log('L2d', setX(sl, 9), sl.x);
      const ne = Object.preventExtensions({ x: 1, y: 2 }); log('L2e', setX(ne, 9), ne.x);
      const del = { x: 1, y: 2 }; delete del.x; log('L2f', setX(del, 9), Object.keys(del).join());
      const sym = { x: 1, y: 2, [Symbol.iterator]: 0 }; log('L2g', setX(sym, 9), sym.y);
      log('L2h', setX(a, 6), a.x, a.y);
      const proto = { set x(v) { seen = 'proto' + v; }, get x() { return 'pg'; } }; const inh = Object.create(proto); log('L2i', setX(inh, 3), seen, Object.keys(inh).length);
      const nul = Object.create(null); nul.x = 1; nul.y = 2; log('L2j', setX(nul, 4), nul.x);
    });
    section('L3', () => { // a setter put on Object.prototype after the site is warm must not be skipped by an add
      const add = (o, v) => { o.fresh = v; return o.fresh; };
      for (let i = 0; i < 300; i++) add({ x: 1 }, i);
      let trapped = 'no'; Object.defineProperty(Object.prototype, 'fresh', { set(v) { trapped = 'yes' + v; }, get() { return 'pg'; }, configurable: true });
      log('L3a', add({ x: 1 }, 7), trapped); delete Object.prototype.fresh; log('L3b', add({ x: 1 }, 8));
    });
    section('I1', () => { // instance fields: stores of heap values, appends in the constructor, many instances
      class V { constructor(a, b) { this.x = a; this.y = b; } }
      let sum = 0; for (let i = 0; i < 400; i++) { const v = new V(i, { i }); sum += getX(v) + getY(v).i; setX(v, [i]); sum += getX(v)[0]; }
      log('I1a', sum);
      const v = new V(1, 2); warm(setY, v, 'w'); log('I1b', v.y, Object.keys(v).join());
      class W extends V { constructor() { super(3, 4); this.z = 5; } } const w = new W(); log('I1c', warm(getX, w), warm(getY, w), setX(w, 6), w.z);
      class U { constructor(k) { if (k) this.y = 'y1'; this.x = 'x1'; if (!k) this.y = 'y2'; } } const u1 = new U(true), u2 = new U(false);
      let acc = ''; for (let i = 0; i < 200; i++) { acc = getX(i & 1 ? u1 : u2) + getY(i & 1 ? u1 : u2); } log('I1d', acc, getY(u1), getY(u2), setX(u1, 'n1'), setX(u2, 'n2'), Object.keys(u1).join(), Object.keys(u2).join());
    });
    section('I2', () => { // an instance that outgrows its inline fields, then loses and regains one
      class G { constructor() { this.x = 0; } m(a) { return 'G' + this.x + a; } }
      const g = new G(); warm(getX, g); warm(callM, g, 1);
      for (let i = 0; i < 40; i++) g['extra' + i] = i;
      log('I2a', getX(g), warm(getX, g), setX(g, 7), callM(g, 2), warm(callM, g, 3), Object.keys(g).length);
      delete g.x; log('I2b', getX(g), tryit(() => callM(g, 4)), 'x' in g); g.x = 'back'; log('I2c', getX(g), callM(g, 5), Object.keys(g).pop());
      g.m = function (a) { return 'own' + a; }; log('I2d', callM(g, 6), warm(callM, g, 7)); delete g.m; log('I2e', callM(g, 8));
      const h = new G(); log('I2f', getX(h), callM(h, 9));
    });
    section('M1', () => { // type methods through one site: replaced, shadowed, inherited, static
      class A { constructor() { this.x = 'a'; } m(a) { return 'A.m' + this.x + a; } }
      class B extends A { constructor() { super(); this.x = 'b'; } }
      class C extends B { m(a) { return 'C.m' + super.m(a); } }
      const a = new A(), b = new B(), c = new C();
      log('M1a', warm(callM, a, 1), warm(callM, b, 2), warm(callM, c, 3));
      A.prototype.m = function (a) { return 'A2' + this.x + a; }; log('M1b', callM(a, 1), callM(b, 2), callM(c, 3));
      B.prototype.m = function (a) { return 'B2' + a; }; log('M1c', callM(a, 1), callM(b, 2), callM(c, 3));
      delete B.prototype.m; log('M1d', callM(b, 2), warm(callM, b, 2));
      b.m = (a) => 'arrow' + a; log('M1e', callM(b, 1), callM(new B(), 1)); b.m = undefined; log('M1f', tryit(() => callM(b, 1))); delete b.m; log('M1g', callM(b, 1));
      Object.defineProperty(A.prototype, 'm', { get() { return (a) => 'getter' + a; }, configurable: true }); log('M1h', callM(a, 1), warm(callM, a, 2), callM(c, 3));
    });
    section('M2', () => { // the callee is fixed before its arguments are evaluated; zero and many arguments
      class T { m() { return 'zero'; } n(a, b, c) { return [a, b, c].join('-'); } }
      const t = new T(); const three = (o, a) => o.n(a, 2, 'k'); const nested = o => o.n(o.m(), o.m(), 1);
      log('M2a', warm(call0, t), warm(three, t, 1), warm(nested, t));
      const swap = o => o.n((T.prototype.n = () => 'late', 1), 2, 3); log('M2b', swap(t), three(t, 1));
      const thrower = o => o.m(undefinedName); log('M2c', tryit(() => thrower(t)), tryit(() => call0(null)), tryit(() => call0(undefined)), tryit(() => call0({})), tryit(() => call0(1)));
    });
    section('M3', () => { // natives and literals at method sites that were warm on a class
      class K { m(a) { return 'K' + a; } has(a) { return 'Khas' + a; } }
      const has = (o, a) => o.has(a); const k = new K(); log('M3a', warm(has, k, 1));
      const map = new Map([[1, 2]]), set = new Set([1]); log('M3b', has(map, 1), has(set, 2), warm(has, map, 3), has(k, 4));
      map.has = () => 'ownhas'; log('M3c', has(map, 1), has(new Map(), 1)); delete map.has; log('M3d', has(map, 1));
      const lit = { m(a) { return 'lit' + a; } }; const arr = [3, 1, 2]; arr.m = function (a) { return 'arr' + this.length + a; };
      log('M3e', callM(lit, 1), callM(arr, 2), callM(new K(), 3), warm(callM, lit, 4));
    });
    section('P1', () => { // one site, many classes: loads, stores and calls
      const classes = []; for (let i = 0; i < 7; i++) { classes.push(i % 2 ? class { constructor() { this.x = 'x' + i; this.y = i; } m(a) { return 'c' + i + a; } } : class { constructor() { this.y = i; this.x = 'x' + i; } m(a) { return 'd' + i + this.y + a; } }); }
      const os = classes.map(C => new C()); let acc = '';
      for (let round = 0; round < 60; round++) { for (let n = 2; n <= os.length; n++) { for (let i = 0; i < n; i++) { const o = os[i]; acc = getX(o) + getY(o) + callM(o, round); setY(o, round); } } }
      log('P1a', acc, os.map(getY).join(), os.map(o => setX(o, 'n')).join());
      classes[1].prototype.m = () => 'repl'; os[2].m = () => 'own'; Object.defineProperty(os[3], 'x', { get() { return 'acc'; } }); delete os[4].y; Object.freeze(os[5]);
      log('P1b', os.map(o => tryit(() => callM(o, 0))).join(), os.map(getX).join(), os.map(getY).join(), os.map(o => tryit(() => setX(o, 'q'))).join());
    });
    section('G1', () => { // caches must not keep a replaced method or a dead class reachable for a read
      let C = class { constructor() { this.x = 1; } m() { return 'first'; } }; let c = new C(); log('G1a', warm(call0, c), warm(getX, c), warm(setX, c, 2));
      C.prototype.m = function () { return 'second' + churn(1); }; churn(60000); log('G1b', call0(c), warm(call0, c));
      c = null; C = null; churn(120000); const D = class { constructor() { this.x = 'd'; } m() { return 'dm'; } }; const d = new D(); log('G1c', call0(d), getX(d), setX(d, 'e'), warm(call0, d));
    });
})();

console.log(out.join('\n'));
