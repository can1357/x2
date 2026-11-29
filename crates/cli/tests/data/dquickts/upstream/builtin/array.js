// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --jit-hotloop=4 %s
// STDOUT: ../../../ok.out
// Ported from dquickts tests/test_builtin.js (test_array, test_array_length, test_array_shift, test_array_unshift, test_sort_identical_values) at 6a051e88d97c; see ../LICENSE.
// The test functions are unchanged.
import { assert, assert_throws, throw_error } from "./assert.js";

function test_array()
{
    var a, err;

    a = [1, 2, 3];
    assert(a.length, 3, "array");
    assert(a[2], 3, "array1");

    a = new Array(10);
    assert(a.length, 10, "array2");

    a = new Array(1, 2);
    assert(a.length === 2 && a[0] === 1 && a[1] === 2, true, "array3");

    a = [1, 2, 3];
    a.length = 2;
    assert(a.length === 2 && a[0] === 1 && a[1] === 2, true, "array4");

    a = [];
    a[1] = 10;
    a[4] = 3;
    assert(a.length, 5);

    a = [1,2];
    a.length = 5;
    a[4] = 1;
    a.length = 4;
    assert(a[4] !== 1, true, "array5");

    a = [1,2];
    a.push(3,4);
    assert(a.join(), "1,2,3,4", "join");

    a = [1,2,3,4,5];
    Object.defineProperty(a, "3", { configurable: false });
    err = false;
    try {
        a.length = 2;
    } catch(e) {
        err = true;
    }
    assert(err && a.toString() === "1,2,3,4");
}

/* setting the length of a sparse array removes all the elements above
   it: removing many of them compacts the properties, which moves the
   remaining ones */
function test_array_length()
{
    var a, i, err;

    a = [];
    for(i = 0; i < 40; i++)
        a[2 * i + 1] = i;
    a.name = "sparse";
    a.length = 4;
    assert(a.length, 4);
    assert(Object.keys(a).join(), "1,3,name");
    assert(a[3], 1);
    assert(79 in a, false);
    a.length = 0;
    assert(Object.keys(a).join(), "name");
    assert(a.name, "sparse");

    /* a non configurable element stops it */
    a = [];
    for(i = 0; i < 40; i++)
        a[2 * i + 1] = i;
    Object.defineProperty(a, "5", { configurable: false });
    err = false;
    try {
        a.length = 0;
    } catch(e) {
        err = e instanceof TypeError;
    }
    assert(err);
    assert(a.length, 6);
    assert(Object.keys(a).join(), "1,3,5");
}

/* shift() leaves free slots before the elements of a fast array: they
   must be reused or kept through the other array mutations */
function test_array_shift()
{
    var a = [], ref = [], seed = 5, it, op, v, i, s, n;
    function rnd(n) {
        seed = (seed * 1103515245 + 12345) & 0x7fffffff;
        return seed % n;
    }
    function check() {
        assert(a.length, ref.length);
        for (i = 0; i < ref.length; i++)
            assert(a[i], ref[i]);
    }
    for (it = 0; it < 3000; it++) {
        op = rnd(8);
        v = it;
        switch (op) {
        case 0: case 1: case 2:
            a.push(v);
            ref[ref.length] = v;
            break;
        case 3: case 4:
            assert(a.shift(), ref.length ? ref[0] : undefined);
            ref = ref.slice(1);
            break;
        case 5:
            a.unshift(v);
            ref = [v].concat(ref);
            break;
        case 6:
            s = rnd(ref.length + 1);
            n = rnd(3);
            a.splice(s, n, v);
            ref = ref.slice(0, s).concat([v], ref.slice(s + n));
            break;
        case 7:
            if (rnd(10) == 0) {
                n = rnd(ref.length + 1);
                a.length = n;
                ref.length = n;
            }
            break;
        }
        if ((it & 7) == 0)
            check();
    }
    check();
    /* queue at a constant size: the free slots are reused */
    a = [];
    for (i = 0; i < 1000; i++)
        a.push(i);
    for (i = 0; i < 10000; i++)
        a.push(a.shift());
    assert(a.length, 1000);
    for (i = 0; i < 1000; i++)
        assert(a[i], i);
    /* drained to empty then refilled */
    while (a.length)
        a.shift();
    a.push(1, 2, 3);
    assert(a.join(), "1,2,3");
}

/* unshift() of a fast array uses the free slots before the elements.
   Building an array with unshift() was O(n^2): it takes seconds if this
   regresses */
function test_array_unshift()
{
    var a, i, f, n = 200000;
    a = [];
    for (i = 0; i < n; i++)
        a.unshift(i);
    assert(a.length, n);
    assert(a[0], n - 1);
    assert(a[n - 1], 0);
    a = [3, 4];
    assert(a.unshift(1, 2), 4);
    assert(a.join(), "1,2,3,4");
    for (i = 0; i < 1000; i++)
        a.unshift(-i);
    assert(a.length, 1004);
    assert(a[0], -999);
    assert(a[1003], 4);
    /* the free slots are kept by push() and shift() */
    for (i = 0; i < 500; i++)
        a.shift();
    a.push(9);
    a.unshift(8);
    assert(a.length, 506);
    assert(a[0], 8);
    assert(a[505], 9);
    /* deque at a constant size */
    a = [];
    for (i = 0; i < 10000; i++) {
        a.unshift(i);
        if (a.length > 50)
            assert(a.pop(), i - 50);
    }
    assert(a[0], 9999);
    assert(a.length, 50);
    /* the free slots that pop() leaves after the elements are used
       before the block is reallocated: the elements are moved */
    a = [];
    for (i = 0; i < 100; i++)
        a.push(i);
    for (i = 0; i < 60; i++)
        a.pop();
    assert(a.unshift(-3, -2, -1), 43);
    a.push(40);
    a.unshift(-4);
    assert(a.length, 45);
    for (i = 0; i < 45; i++)
        assert(a[i], i - 4);
    a = [];
    assert(a.unshift(), 0);
    assert(a.unshift(1), 1);
    assert(a[0], 1);
    /* the non extensible arrays and read-only lengths keep the
       generic path */
    f = Object.freeze([1]);
    assert_throws(TypeError, () => f.unshift(0));
    assert(f.join(), "1");
    a = [1, 2];
    Object.defineProperty(a, "length", { writable: false });
    assert_throws(TypeError, () => a.unshift(0));
}

function test_sort_identical_values()
{
    var calls, o = {};
    calls = 0;
    [o, o, o].sort(function(a, b) { calls++; return 0; });
    assert(calls >= 2);
    calls = 0;
    [1, 1].toSorted(function(a, b) { calls++; return 0; });
    assert(calls >= 1);
}

test_array();
test_array_length();
test_array_shift();
test_array_unshift();
test_sort_identical_values();
console.log("ok");
