// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --jit-hotloop=4 %s
// STDOUT: ../../../ok.out
// Ported from dquickts tests/test_builtin.js (test_string_append, rope_concat, test_rope, test_template_rope) at 6a051e88d97c; see ../LICENSE.
// The test functions are unchanged.
import { assert, assert_throws, throw_error } from "./assert.js";

/* 's += x' grows a string held only by 's' in place: the other
   references to it must not see the change. The loops read the string
   between appends, which was O(n^2) when the string was a rope: they
   take seconds if this regresses. */
function test_string_append()
{
    var s, t, w, u, k, o, a, r, i, n = 200000;
    s = "";
    for (i = 0; i < n; i++) {
        s += "ab";
        if (s.charCodeAt(s.length - 1) != 98)
            throw_error("append");
    }
    assert(s.length, 2 * n);
    assert(s.slice(0, 6), "ababab");
    t = s;
    s += "c";
    assert(t.length, 2 * n);
    assert(s.length, 2 * n + 1);
    assert(s.slice(-2), "bc");
    /* starting from a rope */
    s = "x".repeat(10000) + "y".repeat(10000);
    for (i = 0; i < n; i++) {
        s += "z";
        if (s.indexOf("zz", s.length - 3) < 0 && i > 0)
            throw_error("append to a rope");
    }
    assert(s.length, 20000 + n);
    assert(s.slice(9999, 10001), "xy");
    /* a rope flattened by a read: its flat string is appended to in
       place unless something else references it or the rope */
    s = "x".repeat(10000) + "y".repeat(10000);
    t = s;
    s.indexOf("q");
    s += "z";
    assert(t.length, 20000);
    assert(s.slice(-2), "yz");
    s = "x".repeat(10000) + "y".repeat(10000);
    t = String(s);
    s += "z";
    s += "z";
    assert(t.length, 20000);
    assert(t.slice(-2), "yy");
    assert(s.length, 20002);
    assert(s.slice(9999, 10001) + s.slice(-3), "xyyzz");
    s = "x".repeat(10000) + "y".repeat(10000);
    s.indexOf("q");
    s += "\u1234";
    s += "z";
    assert(s.length, 20002);
    assert(s.slice(-3), "y\u1234z");
    /* 8 bit string receiving a 16 bit character, then 8 bit ones */
    w = "x".repeat(600);
    w += "\u1234";
    for (i = 0; i < n; i++) {
        w += "a";
        if (w.charCodeAt(w.length - 1) != 97)
            throw_error("append after widening");
    }
    assert(w.length, 601 + n);
    assert(w.charCodeAt(600), 0x1234);
    /* 16 bit string + 8 bit string */
    u = "\u1234".repeat(600);
    u += "abc";
    assert(u.length, 603);
    assert(u.slice(-4), "\u1234abc");
    /* the property name of an object is not modified */
    k = "k".repeat(600);
    o = {};
    o[k] = 1;
    k += "z";
    assert(Object.keys(o)[0].length, 600);
    assert(o["k".repeat(600)], 1);
    /* nor when the variable holds the last reference to the property
       name (an atom): an equal string must still find the property */
    for (i = 5; i <= 9000; i = i * 40 - 80) {
        k = "k".repeat(i);
        o = {};
        o[k] = 1;
        o = null;
        k += "z";
        o = {};
        o[k] = 2;
        assert(o["k".repeat(i) + "z"], 2);
        o["k".repeat(i) + "z"] = 3;
        assert(Object.keys(o).length, 1);
        assert(o[k], 3);
    }
    /* appends which make a rope again between two 's += x' (an element
       or a number on the right side): the rope is not copied by each
       's += x', which was O(n^2), the loops would take seconds. It is
       copied when it was read since the last append. */
    a = ["alpha", "beta", "gamma"];
    r = [];
    s = "";
    for (i = 0; i < n; i++) {
        if (i > 0)
            s += ", ";
        s += a[i % 3];
        r.push(a[i % 3]);
        if (i % 20000 == 19999 && s.charCodeAt(s.length - 1) != 97)
            throw_error("append after a read of a rope");
    }
    assert(s === r.join(", "));
    s = "";
    for (i = 0; i < n; i++) {
        s += i;
        s += ",";
    }
    assert(s.length, 1288890);
    assert(s.slice(-14), "199998,199999,");
    /* a let variable */
    {
        let l = "", m;
        for (i = 0; i < 1000; i++)
            l += "ab";
        m = l;
        l += "c";
        assert(m.length, 2000);
        assert(l.length, 2001);
    }
}

function rope_concat(n, dir)
{
    var i, s;
    s = "";
    if (dir > 0) {
        for(i = 0; i < n; i++)
            s += String.fromCharCode(i & 0xffff);
    } else {
        for(i = n - 1; i >= 0; i--)
            s = String.fromCharCode(i & 0xffff) + s;
    }
    
    for(i = 0; i < n; i++) {
        /* test before the assert to go faster */
        if (s.charCodeAt(i) != (i & 0xffff)) {
            assert(s.charCodeAt(i), i & 0xffff);
        }
    }
}

function test_rope()
{
    rope_concat(100000, 1);
    rope_concat(100000, -1);
}

/* ropes flow unflattened through the ToPropertyKey of template
   substitutions and computed property names. The loop was O(n^2) when
   the substitution was flattened: it takes seconds if this regresses */
function test_template_rope()
{
    var s, i, k, o, C, f, x, rest, n = 200000, len = 0;
    s = "";
    for (i = 0; i < n; i++) {
        s = `${s}${i}`;
        len += String(i).length;
    }
    assert(s.length, len);
    assert(s.slice(0, 12), "012345678910");
    assert(s.slice(-6), "199999");
    assert(`<${s}>`.length, len + 2);
    assert_throws(TypeError, () => `${Symbol()}`);

    /* ropes as computed keys */
    k = "a".repeat(10000) + "b".repeat(10000);
    o = { [k]: 1, [k + "f"]: function() {} };
    assert(o[k.slice(0)], 1);
    assert(o[k + "f"].name, k + "f");
    C = class { [k] = 2; [k + "m"]() { return 3; } static [k + "s"] = 4; };
    x = new C();
    assert(x[k], 2);
    assert(x[k + "m"](), 3);
    assert(C[k + "s"], 4);
    ({ [k]: f, ...rest } = { [k]: 5, z: 6 });
    assert(f, 5);
    assert(Object.keys(rest).join(), "z");
    class D extends C {
        g() { return super[k + "m"](); }
        h() { super[k + "v"] += 9; return this[k + "v"]; }
    }
    assert(new D().g(), 3);
    C.prototype[k + "v"] = 1;
    assert(new D().h(), 10);

    /* accessors, class names and destructuring to a member */
    o = { get [k + "g"]() { return 7; }, set [k + "g"](v) { f = v; },
          [k + "c"]: class {} };
    o[k + "g"] = 8;
    assert(o[k + "g"], 7);
    assert(f, 8);
    assert(Object.getOwnPropertyDescriptor(o, k + "g").get.name,
           "get " + k + "g");
    assert(o[k + "c"].name, k + "c");
    ({ [k]: o.d = 11, ...rest } = { z: 6 });
    assert(o.d, 11);
    assert(Object.keys(rest).join(), "z");
}

test_string_append();
test_rope();
test_template_rope();
console.log("ok");
