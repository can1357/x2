// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --jit-hotloop=4 %s
// STDOUT: ../../../ok.out
// Ported from dquickts tests/test_builtin.js (test_json, test_duplicate_keys) at 6a051e88d97c; see ../LICENSE.
// Adapted: the two assert_json_error cases check qjs's e.stack line:column format and are not ported.
import { assert, assert_throws, throw_error } from "./assert.js";

function test_json()
{
    var a, s;
    s = '{"x":1,"y":true,"z":null,"a":[1,2,3],"s":"str"}';
    a = JSON.parse(s);
    assert(a.x, 1);
    assert(a.y, true);
    assert(a.z, null);
    assert(JSON.stringify(a), s);

    /* indentation test */
    assert(JSON.stringify([[{x:1,y:{},z:[]},2,3]],undefined,1),
`[
 [
  {
   "x": 1,
   "y": {},
   "z": []
  },
  2,
  3
 ]
]`);

    /* assert_json_error(...) x2: qjs e.stack positions, not ported */
}

/* duplicate keys found with a hash of their atoms */
function test_duplicate_keys()
{
    var o, ks, i, t, ne, sym, p, n;
    /* JSON.stringify() replacer array: first occurrence order, numbers
       and String/Number objects converted to strings, others ignored */
    o = { a: 1, b: 2, 1: 3, 2: 4 };
    assert(JSON.stringify(o, ["b", "a", "b", 1, "1", new String("a"),
                              new Number(2), {}, null, true]),
           '{"b":2,"a":1,"1":3,"2":4}');
    assert(JSON.stringify(o, []), "{}");
    ks = [];
    o = {};
    for (i = 0; i < 1000; i++) {
        ks.push("k" + (i % 500));
        o["k" + i] = i;
    }
    assert(JSON.stringify(o, ks), JSON.stringify(o, ks.slice(0, 500)));

    /* proxy ownKeys trap result */
    assert_throws(TypeError, () => Reflect.ownKeys(new Proxy({}, { ownKeys: () => ["a", "b", "a"] })));
    sym = Symbol();
    assert_throws(TypeError, () => Reflect.ownKeys(new Proxy({}, { ownKeys: () => [sym, "a", sym] })));
    t = {};
    Object.defineProperty(t, "x", { value: 1, configurable: false });
    assert_throws(TypeError, () => Reflect.ownKeys(new Proxy(t, { ownKeys: () => ["y"] })));
    assert(Reflect.ownKeys(new Proxy(t, { ownKeys: () => ["y", "x"] })).join(), "y,x");
    ne = Object.preventExtensions({ a: 1, b: 2 });
    assert_throws(TypeError, () => Reflect.ownKeys(new Proxy(ne, { ownKeys: () => ["a"] })));
    assert_throws(TypeError, () => Reflect.ownKeys(new Proxy(ne, { ownKeys: () => ["a", "b", "c"] })));
    assert(Reflect.ownKeys(new Proxy(ne, { ownKeys: () => ["b", "a"] })).join(), "b,a");
    p = new Proxy({}, { ownKeys: () => ks.slice(0, 500) });
    assert(Reflect.ownKeys(p).length, 500);
    assert_throws(TypeError, () => Reflect.ownKeys(new Proxy({}, { ownKeys: () => ks })));

    /* short lists are searched linearly, longer ones with a hash table:
       same results on both sides of the limits (16 and 96 keys) */
    for (n = 1; n <= 130; n++) {
        ks = [];
        o = {};
        for (i = 0; i < n; i++) {
            ks.push(i % 3 == 0 ? String(i) : "k" + i);
            o[ks[i]] = i;
        }
        t = ks.slice().reverse();
        assert(Reflect.ownKeys(new Proxy({}, { ownKeys: () => t })).join(), t.join());
        assert_throws(TypeError, () => Reflect.ownKeys(new Proxy({}, { ownKeys: () => t.concat(t[0]) })));
        assert_throws(TypeError, () => Reflect.ownKeys(new Proxy({}, { ownKeys: () => t.concat(t[n - 1]) })));
        ne = Object.freeze(Object.assign({}, o));
        assert(Reflect.ownKeys(new Proxy(ne, { ownKeys: () => t })).join(), t.join());
        assert_throws(TypeError, () => Reflect.ownKeys(new Proxy(ne, { ownKeys: () => t.slice(1) })));
        assert_throws(TypeError, () => Reflect.ownKeys(new Proxy(ne, { ownKeys: () => t.concat("z") })));
        assert_throws(TypeError, () => Reflect.ownKeys(new Proxy(ne, { ownKeys: () => t.slice(1).concat(t[1]) })));
        assert(JSON.stringify(o, t.concat(t[n - 1], "z", t[0])),
               "{" + t.map(k => '"' + k + '":' + o[k]).join() + "}");
        assert(JSON.stringify(o, [t[0]].concat(t)),
               "{" + t.map(k => '"' + k + '":' + o[k]).join() + "}");
    }

    /* large lists, O(n^2) before: they take seconds if this regresses */
    n = 100000;
    ks = [];
    o = {};
    for (i = 0; i < n; i++) {
        ks.push("k" + i);
        o["k" + i] = i;
    }
    ks.push("k0");
    assert(JSON.stringify(o, ks), JSON.stringify(o));
    assert_throws(TypeError, () => Reflect.ownKeys(new Proxy(o, { ownKeys: () => ks })));
    ks.pop();
    assert(Reflect.ownKeys(new Proxy(o, { ownKeys: () => ks })).length, n);
}

test_json();
test_duplicate_keys();
console.log("ok");
