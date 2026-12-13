//! The object-level recorder lowerings end to end (`record/{access,iter,calls}.rs`): hot loops
//! reading globals, attributes, list/tuple/dict items, cells, iterating lists, tuples, ranges
//! and `enumerate`, unpacking pairs, calling whitelisted builtins and inlined Python functions,
//! appending, adding, deleting, testing membership and formatting are recorded by the engine's
//! [`TraceRecorder`] (no backend, so finished traces are kept). Every trace verifies against
//! the helper table and its dump parses back to the same IR; the trace of each loop holds the
//! documented inline lowering (jit-ir.md §3.5) and no `CALLG`; recording changes no result
//! (expected values from CPython 3.15).
#![cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]

use abi::Value;
use jit::Engine;
use jit::ir::{dump, parse, verify};
use jit::record::{Finished, TraceRecorder};
use objects::dict::{self, Dict};
use objects::{Gc, Name, intern};
use vm::{Driver, Interpreter, VmConfig, VmThread, call, function};

const SOURCE: &str = r#"
import math

K = 3

class P:
    def __init__(self, x):
        self.x = x

class CallbackOwner:
    def __init__(self, bias):
        self.bias = bias
    def apply(self, x):
        return self.bias + x

def pass_method(f, alias, i):
    if i == 63:
        receiver = f.__self__
        receiver.apply = None
        # The side exit must recreate one wrapper for both aliases, bound to the
        # original descriptor even though the instance now shadows it.
        assert f is alias
        assert alias.__func__ is CallbackOwner.apply
    return alias(i)

def bound_callbacks(n):
    owners = (CallbackOwner(3), CallbackOwner(7))
    total = 0
    for i in range(n):
        callback = owners[i & 1].apply
        total += pass_method(callback, callback, i)
    return total

def globals_loop(n):
    t = 0
    i = 0
    while i < n:
        t = t + K
        i = i + 1
    return t

def attrs(n):
    p = P(0)
    t = 0
    i = 0
    while i < n:
        p.x = i
        t = t + p.x
        i = i + 1
    return t

def items(n):
    xs = [1, 2, 3, 4]
    ts = (5, 6, 7)
    t = 0
    i = 0
    while i < n:
        xs[1] = i
        t = t + xs[1] + xs[-1] + ts[2]
        i = i + 1
    return t

def numeric_flags(n):
    from array import array
    cells = array('i', [0]) * 4
    values = [float('nan'), -0.0, 1.5, 2.0]
    limits = [1.0, 0.0, 2.0, 1.0]
    total = 0
    for i in range(n):
        k = i & 3
        a, b = values[k], limits[k]
        cells[k] = a < b
        total += cells[k] + 2*int(a == b) + 4*(a <= b) + 8*(a != b) + 16*(a > b) + 32*(a >= b)
    assert list(cells) == [0, 0, 1, 0]
    return total

def word32_floats(n):
    from array import array
    a = array('f', [0])
    total = 0.0
    for i in range(n):
        a[-1] = 16777216.0 + (i & 1)  # midway rounds to even
        total += a[-1]
    return total

def word32_ints(n):
    from array import array
    a = array('i', [-2147483648, 2147483647])
    total = 0
    for i in range(n):
        a[1] = -i
        total += a[0] + a[1]
    return total

def word64_words(n):
    from array import array
    values = [-(1 << 63), (1 << 63) - 1, 3, (0x12345678 << 32) | 0xdeadbeef]
    packed = array('q', values)
    out = array('q', [0]) * 4
    for i in range(n):
        j = i & 3
        out[j] = packed[j]
    assert out.tobytes() == packed.tobytes() and list(out) == values
    return n

def signed_view_aliases(n):
    from array import array
    import sys
    a = array('q', [0, 0, 0])
    words = memoryview(a).cast('B').cast('i')[2:4]
    low = 0 if sys.byteorder == 'little' else 1
    for i in range(n):
        a[1] = (i << 32) + 7
        words[low] = -1
        assert a[1] == (i << 32) + (1 << 32)-1
        assert words[low] == -1
    readonly = words.toreadonly()
    for view in [words]*n + [readonly]:
        try:
            view[low] = 5
        except TypeError:
            assert view is readonly
        else:
            assert view is words
    words.release()
    try:
        words[low] = 6
    except ValueError:
        assert readonly[low] == 5
    else:
        raise AssertionError("released alias accepted a store")
    return n

def word64_guards(n):
    from array import array
    import gc
    lo, hi = -(1 << 63), (1 << 63) - 1

    # One boxed input slot changes between immediates, bools and exact big ints.
    values = [lo, hi, 7, True] * (n // 4)
    for code in ('q', 'l'):
        a = array(code, [0])
        if a.itemsize != 8:
            continue
        for x in values:
            a[-1] = x
            assert a[-1] == x
        for bad in (1 << 63, lo - 1, 1 << 130):
            a[0] = lo
            try:
                for x in [hi] * n + [bad]:
                    a[0] = x
            except OverflowError:
                assert a[0] == hi
            else:
                raise AssertionError("wide overflow truncated")

    # The cold branch reconstructs an unboxed load at a side exit, including both
    # limits and values on either side of the immediate/heap representation change.
    source = array('q', [lo, hi, 1 << 48, 1])
    for stop in range(4):
        for i in range(n + 4):
            value = source[i & 3]
            if i == n + stop:
                break
        assert value == [lo, hi, 1 << 48, 1][stop]

    a = array('q', [0, 1, 2])
    for i in range(n):
        j = -1 - (i & 1)
        before = a[j]
        a.append(i + 3)
        assert a[j] == before + 1
    view = memoryview(a)
    for i in range(n):
        a[0] = lo
        view[0] = hi
        assert a[0] == hi
    view.release()

    class Override(array):
        def __setitem__(self, k, v):
            self.seen = v
        def __getitem__(self, k):
            return self.seen + 1

    other = Override('q', [0])
    for dest in [a] * n + [other]:
        dest[-1] = lo
        last = dest[-1]
    assert other.seen == lo and last == lo + 1 and other.tobytes() == bytes(8)

    class Shrink:
        def __index__(self):
            a.clear()
            gc.collect()
            return 1

    try:
        for x in [hi] * n + [Shrink()]:
            a[0] = x
    except IndexError:
        assert len(a) == 0
    else:
        raise AssertionError("store survived resize during coercion")
    return n

def word32_index(n):
    from array import array
    lowest = -2147483648
    a = array('i', [0] * 9 + [lowest])
    total = 0
    for i in range(n):
        a[3] = 0
        total += a.index(lowest, -8, 100)
        a[3] = lowest
        total += a.index(lowest, -8, 100)
    return total

def word32_index_fallback(n):
    from array import array
    a = array('i', [1, 0, 1])
    view = memoryview(a)
    f = a.index
    for i in range(n):
        view[0] = 0
        assert f(True) == 2
        view[0] = 1
        assert array.index(a, 1) == 0
        view[0] = 0
        assert array.index(a, 1) == 2
    view.release()
    # After a long run of hits at one call site, a miss must replay ValueError.
    for i in range(n):
        try:
            hit = f(1 if i + 1 < n else 99)
        except ValueError:
            assert i + 1 == n
            break
        assert hit == 2
    else:
        assert False
    # Converts both bounds before normalizing them against the resized array.
    events = []
    class Bound:
        def __init__(self, value):
            self.value = value
        def __index__(self):
            events.append(self.value)
            a.append(7)
            return self.value
    assert f(7, Bound(-1), Bound(100)) == 4 and events == [-1, 100]
    # With an omitted stop, later comparisons visit newly appended items.
    class Compare:
        def __eq__(self, item):
            if item == 0 and len(a) == 5:
                a.append(41)
            return item == 41
    assert f(Compare()) == 5 and f(7.0, 2) == 3
    assert f(1, -(1 << 100), 1 << 100) == 2
    for args in [(1, 3), (1, 3, 2), (1, 0, -100), (1 << 32,)]:
        try:
            f(*args)
        except ValueError:
            continue
        assert False
    a.clear()
    try:
        f(1)
    except ValueError:
        return n
    assert False

def word32_guards(n):
    from array import array
    from struct import pack
    class Override(array):
        def __setitem__(self, key, val):
            self.last = val
        def __getitem__(self, key):
            return self.last + 3

    def round_last(a, x):
        a[-1] = x
        return a[-1]

    scratch = array('f', [0.0])
    view = memoryview(scratch)
    double = array('d', [0.0])
    subclass = Override('f', [0.0])
    cells = [scratch] * (n - 2) + [double, subclass]
    x = 16777217.0
    for i, cell in enumerate(cells):
        answer = round_last(cell, x)
        if i < n - 2:
            assert answer == 16777216.0 and view[0] == answer
        elif i == n - 2:
            assert answer == x
        else:
            assert answer == x + 3 and cell.tobytes() == bytes(4)
    for i in range(n):
        scratch[0] = 0.5
        view[0] = -0.0
        assert pack('d', scratch[0]) == pack('d', -0.0)
    view.release()

    # Widening an unusual negative signaling NaN must preserve its sign and
    # canonicalize its payload exactly as the interpreter's boxed float does.
    source = array('f')
    source.frombytes(pack('I', 0xff800005))
    for i in range(n):
        scratch[0] = source[0]
    assert scratch.tobytes() == pack('I', 0xffc00000)
    assert source.tobytes() == pack('I', 0xff800005)

    for i in range(n):
        scratch[0] = i
        scratch.extend([0.0] * (i + 1))
        assert scratch[0] == i and scratch[-1] == 0.0
    nums = array('i', [0, 1, 2])
    for i in range(n):
        j = -1 - (i & 1)
        old = nums[j]
        nums.append(i + 3)
        assert nums[j] == old + 1 == i + 3 - (i & 1)
    scratch.clear()
    try:
        round_last(scratch, 1.0)
    except IndexError:
        assert not scratch
    else:
        raise AssertionError("empty array accepted store")

    for bad in (2147483648, -2147483649):
        a = array('i', [0])
        try:
            for i in range(n):
                a[0] = i if i < n - 1 else bad
        except OverflowError:
            assert a[0] == n - 2
        else:
            raise AssertionError("out-of-range integer accepted")
    return n

def mapping(n):
    d = {}
    t = 0
    i = 0
    while i < n:
        d['k'] = i
        t = t + d['k']
        i = i + 1
    return t

def move_keyword(d, key):
    d.move_to_end(key, last=True)

def ordered_keyword_calls(n):
    from _collections import OrderedDict
    d = OrderedDict([(0, 0), (1, 0), (2, 0)])
    for i in range(n):
        move_keyword(d, i & 1)
    return d.popitem(last=False)[0]

def dict_update(n):
    d = {0: 10, 512: 20}
    for i in range(n):
        key = (i & 1) * 512
        d[key] = d.get(key, 7) + 1
    return d[512]

def dict_collision_churn(n):
    d = {0: 0, 512: 0, 1024: 0, 1536: 0}
    for i in range(n):
        key = (i & 3) * 512
        value = d[key] + 1
        d[key] = value
        del d[key]
        d[key] = value
    return sum(d.values())

def dict_fill_then_update(n):
    d = {}
    for i in range(n):
        key = i % 64
        d[key] = d.get(key, 7) + 1
    return d[5]

def remembered_items(n):
    import gc
    xs = [None] * n
    # The first probe bucket and the physical entry index are deliberately different.
    d = {i: None for i in range(n - 1, -1, -1)}
    gc.collect()
    for i in range(64):
        j = n - 1 - i * 13
        # The same boxed store sees both immediate and heap values.
        xs[j - n] = (i, (i,))[i & 1]
        d[j] = (i + 1,)
    gc.collect(0)
    total = 0
    for i in range(64):
        j = n - 1 - i * 13
        x = xs[j]
        total += (x[0] if i & 1 else x) + d[j][0]
    return total

def dict_reinsert(n):
    d = {1: 0}
    for i in range(n):
        old = d.get(1)
        del d[1]
        d[1] = -1
        d[1] = old + 1
    return d[1]

def dict_delete_collision_mode(n):
    clean = {0: 0, 1: 1}
    collided = {0: 0, 512: 2}
    for d in [clean] * n + [collided]:
        d[0] = 0
        del d[0]
    # The collision-free deletion trace must exit on the final dict.
    return collided[512]

def dict_delete_wide_bucket(n):
    d = {i: i for i in range(300)}
    d[65536] = 3
    for i in range(n):
        del d[0]
        d[0] = i
    return d[65536]

class ProbeKey:
    def __init__(self):
        self.calls = 0
    def __hash__(self):
        return 255
    def __eq__(self, other):
        self.calls += 1
        return other == 255

def dict_probe_exits(n):
    large = {i: i for i in range(300)}
    key = ProbeKey()
    collision = large.copy()
    del collision[255]
    collision[key] = 5
    small = {255: 4}
    empty = {}
    for d in [large] * n + [collision, small, empty]:
        d[255] = d.get(255, 20) + 1
    return large[255] + collision[key] + small[255] + empty[255] + key.calls

def cells(n):
    c = 0
    def bump():
        return c
    t = 0
    i = 0
    while i < n:
        c = i
        t = t + c
        i = i + 1
    return t + bump()

def change_caller_cell():
    import sys
    local = sys._getframe(1).f_locals
    local['x'] = (local['x'][0] + 1,)

def maybe_share_cell(x, save):
    x = (x + 1,)
    if save:
        def get():
            return x
        def put(value):
            nonlocal x
            x = value
        change_caller_cell()
        return get, put
    return x[0]

def guarded_cells(n):
    import gc
    pairs = []
    total = 0
    for i in range(n):
        value = maybe_share_cell(i, i >= n - 2)
        if i < n - 2:
            total += value
        else:
            pairs.append(value)
    (get, put), (other, _) = pairs
    if get.__closure__[0] is not put.__closure__[0] or get.__closure__[0] is other.__closure__[0]:
        return -1
    gc.collect()
    put((get()[0] + 10,))
    return total + get()[0] + other()[0]

def iterate_list(n):
    xs = list(range(n))
    t = 0
    for x in xs:
        t = t + x
    return t

def iterate_tuple(n):
    xs = tuple(range(n))
    t = 0
    for x in xs:
        t = t + x
    return t

def ranged(n):
    t = 0
    for i in range(n):
        t = t + i
    return t

def unpacked(n):
    pairs = list(zip(range(n), range(1, n + 1)))
    t = 0
    for a, b in pairs:
        t = t + a * b
    return t

def leaves(n):
    xs = [1, 2, 3]
    t = 0.0
    i = 0
    while i < n:
        t = t + math.sqrt(i) + len(xs) + abs(-i) + min(i, 5) + max(i, 2) + math.floor(2.5) + math.cos(i)
        if isinstance(xs, list):
            t = t + 1
        i = i + 1
    return t

class BagMeta(type):
    pass

class Bag(metaclass=BagMeta):
    value = 1

def allocate_only(n):
    bags = []
    for _ in range(n):
        bags.append(Bag())
    return bags[-1].value * len(bags)

def constructor_changes(n):
    assert allocate_only(n) == n
    def initialize(self):
        self.value = 2
    Bag.__init__ = initialize
    assert allocate_only(n) == 2 * n
    kept = Bag()
    kept.value = 3
    BagMeta.__call__ = lambda cls: kept
    return allocate_only(n)

def fma_write(op, xs, y, z, out):
    for i in range(len(xs)):
        out[i] = op(xs[i], y, z)

def fma_cancellation(n):
    x = 1.0000000000000002
    z = -1.0000000000000004
    out = [None] * n
    fma_write(math.fma, [x] * n, x, z, out)
    assert x * x + z == 0.0
    assert out == [2.0**-104] * n
    return out[-1]

def fma_exits(n):
    out = [None] * n
    def last(x, y, z):
        fma_write(math.fma, [1.0] * (n-1) + [x], y, z, out)
        return out[-1]

    assert last(2., 3., 4.) == 10.
    biggest = 1.7976931348623157e308
    assert last(biggest, 2., -biggest) == biggest
    assert math.copysign(1., last(-0., 2., -0.)) == -1.
    assert last(math.inf, 2., 0.) == math.inf
    assert math.isnan(last(math.nan, 2., 0.))

    for x, y, z, expected, error in [
        (biggest, 2., 0., 2., OverflowError),
        (math.inf, 0., 4., 4., ValueError),
        (math.inf, 2., -math.inf, -math.inf, ValueError),
    ]:
        out = [None] * n
        try:
            last(x, y, z)
        except error:
            assert out == [expected] * (n-1) + [None]
        else:
            raise AssertionError("math.fma must replay the failing call")

    conversions = []
    class Operand:
        def __float__(self):
            conversions.append(1)
            return 5.
    assert last(Operand(), 2, 4) == 14. and conversions == [1]
    original = math.fma
    try:
        math.fma = lambda x, y, z: 31.
        assert last(2., 2., 2.) == 31.
    finally:
        math.fma = original
    return n

def variadic_leaves(n):
    total = 0.0
    for i in range(n):
        x = (i & 1) + 0.5
        total += (math.ceil(x) + math.trunc(-x) + math.fabs(-x)
                  + min(x, x + 2., x - 1., x + 3.)
                  + max(x, x + 2., x - 1., x + 3.))
    return total

def bounded_search(n):
    total = 0
    items = [2, 7, 4, 7]
    row = (1, 2, 3)
    for i in range(n):
        total += "a\U0001f600b\U0001f600".index("\U0001f600", i & 1, 3)
        total += items.index(7, -3, -1) + row.index(2)
    return total

def native_leaf_exits(n):
    calls = []
    class Operand:
        def __trunc__(self):
            calls.append("trunc")
            return 9
        def __lt__(self, other):
            calls.append("compare")
            raise ValueError("compare")
        def __index__(self):
            calls.append("index")
            return 0

    def evaluate(trunc, x):
        result = 0
        for _ in range(n):
            result = trunc(x)
        return result

    def minimum(first, last):
        result = None
        for i in range(n):
            result = min(first, 2.0, 0.0, last)
        return result

    def search(end):
        result = 0
        for _ in range(n):
            result = "a\U0001f600b\U0001f600".index("\U0001f600", 1, end)
        return result

    assert evaluate(math.trunc, -3.5) == -3
    assert evaluate(math.trunc, Operand()) == 9 and calls == ["trunc"] * n
    assert evaluate(lambda x: 27, -3.5) == 27
    assert evaluate([5, 8].index, 8) == 1
    assert evaluate((8, 5).index, 8) == 0
    try:
        evaluate([5, 8], 8)
    except TypeError:
        pass
    else:
        raise AssertionError("a list is not a bound method")
    import cmath
    original = cmath.__name__
    try:
        cmath.__name__ = "math"
        assert type(evaluate(cmath.sqrt, 4.0)) is complex
    finally:
        cmath.__name__ = original
    for value, error in [(float("inf"), OverflowError), (float("nan"), ValueError)]:
        try:
            evaluate(math.trunc, value)
        except error:
            pass
        else:
            raise AssertionError("invalid truncation")
    assert evaluate(math.trunc, 2.0**70) == 2**70
    assert math.copysign(1.0, minimum(-0.0, 0.0)) == -1.0
    assert math.isnan(minimum(float("nan"), -99.0))
    assert minimum(1.0, float("nan")) == 0.0
    assert search(3) == 1
    calls.clear()
    try:
        minimum(1.0, Operand())
    except ValueError:
        pass
    try:
        search(Operand())
    except ValueError:
        pass
    assert calls == ["compare", "index"]
    def position(items):
        for _ in range(n):
            result = items.index(2)
        return result
    items = [0, 1, 2]
    assert position(items) == 2
    class Shifting:
        def __eq__(self, other):
            calls.append("shift")
            items.clear()
            return False
    items[0] = Shifting()
    try:
        position(items)
    except ValueError:
        pass
    else:
        raise AssertionError("list.index ignored a comparison mutation")
    assert calls[-1:] == ["shift"] and len(calls) == 3
    return n

def helper(x, y=2):
    return x + y

def inlined(n):
    t = 0
    i = 0
    while i < n:
        t = helper(t)
        i = i + 1
    return t

def appends(n):
    xs = [i for i in range(n)]
    return len(xs)

def pops(n):
    xs = list(range(n))
    total = 0
    for i in range(n + 2):
        try:
            total += xs.pop()
        except IndexError:
            total += 1
    return total

def adds(n):
    s = {i & 7 for i in range(n)}
    return len(s)

def deletes(n):
    d = {}
    i = 0
    while i < n:
        d[i] = i
        del d[i]
        i = i + 1
    return len(d)

def membership(n):
    s = {1, 2, 3}
    t = 0
    i = 0
    while i < n:
        found = (i & 3) in s
        if found:
            t = t + 1
        i = i + 1
    return t

def membership_str(n):
    key = "cached string key"
    s = {key}
    t = 0
    i = 0
    while i < n:
        if key in s:
            t = t + 1
        i = i + 1
    return t

def membership_equal_float(n):
    s = {1.0}
    t = 0
    i = 0
    while i < n:
        if 1 in s:
            t = t + 1
        i = i + 1
    return t

def formatted_length_row(n):
    t = 0
    for i in range(n):
        s = f"{i}:{i * 2:>8}|{'x' if i & 1 else 'y'}"
        alias = s
        t += len(s)
    # The loop's exit must restore both slots to the very same allocation.
    if s is not alias or s != f"{n - 1}:{(n - 1) * 2:>8}|{'x' if (n - 1) & 1 else 'y'}":
        return -1
    return t

def formatted_length_padding(n):
    total = 0
    for i in range(-n, n):
        s = f"{i:界^+12d}|{i:#013_x}|{'𠀀éX':漢>7.2s}"
        total += len(s)
    return total if s == f"{n - 1:界^+12d}|{n - 1:#013_x}|{'𠀀éX':漢>7.2s}" else -1

class BadField:
    def __init__(self):
        self.calls = 0
    def __format__(self, spec):
        self.calls += 1
        raise ValueError(spec)

def formatted_length_deopt(n):
    bad = BadField()
    total = 0
    try:
        for x in [12] * n + [bad]:
            s = f"{x:05}:tail"
            total += len(s)
    except ValueError:
        return total if bad.calls == 1 and s == "00012:tail" else -1
    return -2

def formatted_length_escape(n):
    rows = []
    for i in range(n):
        s = f"{-i}:end"
        rows.append(s)
        k = len(s)
    return k if rows[0] == "0:end" and rows[-1] == f"{1 - n}:end" else -1

def formatted_choices(n):
    total = 0
    for i in range(n):
        s = f"{i:03}:{'zero' if i & 1 else '0'}:{'two' if i % 3 - 1 else 'X'}"
        total += len(s)
    return total

class FormatFlag:
    def __init__(self):
        self.events = 0
    def __bool__(self):
        self.events = self.events * 10 + 1
        return False
    def __format__(self, spec):
        self.events = self.events * 10 + 2
        return "end"

def formatted_choice_exit(n):
    flag = FormatFlag()
    for i, x in enumerate([1, 0] * n + [flag]):
        s = f"{i:03}:{'hot' if x else 'cold'}:{x}"
    return flag.events if s == f"{2 * n:03}:cold:end" else -1

def formatted(n):
    t = 0
    i = 0
    while i < n:
        s = f"{i}:{i % 7}"
        t = t + len(s)
        i = i + 1
    return t

def fused_rows(n):
    xs = list(range(n))
    t = 0
    for k, d in enumerate(xs):
        t = t + k * d
    return t

def unfused_rows(n):
    xs = list(range(n))
    t = 0
    for row in enumerate(xs):
        t = t + row[0] + row[1]
    return t

def zipped(n):
    xs = list(range(n))
    ys = list(range(n // 2))
    ix = iter(xs)
    t = 0
    for a, b in zip(ix, iter(ys)):
        t = t + a - b + 1
    return t * 1000 + next(ix)

def big_count(n):
    t = 0
    for k, d in enumerate(range(n), 2 ** 46 - 50):
        t = t + (k & 1023) + d
    return t

def kw(x, y=1, *, z=2):
    return x + y + z

def star(*args):
    return len(args)

class Point:
    def __init__(self, x, y=2):
        self.x = x
        self.y = y

    def norm1(self):
        return self.x + self.y

def opaque(n):
    t = 0
    i = 0
    while i < n:
        t = t + kw(i, z=3) + star(i, i, i)
        i = i + 1
    return t

def classes(n):
    t = 0
    i = 0
    while i < n:
        p = Point(i)
        t = t + p.norm1() + p.x
        i = i + 1
    return t

def bound(n):
    p = Point(3, 4)
    m = p.norm1
    t = 0
    i = 0
    while i < n:
        t = t + m()
        i = i + 1
    return t

def numbers(n):
    i = 0
    while i < n:
        yield i
        i = i + 1

def generated(n):
    t = 0
    for x in numbers(n):
        t = t + x
    return t

def nested(n):
    t = 0
    for i in range(n):
        for j in range(3):
            t = t + i * j
    return t

def strings(n):
    words = ("alpha", "beta", "gamma", "delta")
    total = 0
    chars = 0
    i = 0
    while i < n:
        a = words[i % 4]
        b = words[(i + 1) % 4]
        first = f"{a}:{i % 100}:{b}"
        second = "-".join((a, b, "end"))
        third = "%s/%02d/%s" % (b, i % 100, a)
        fourth = a + ":" + b + "!"
        total = total + len(first) + len(second) + len(third) + len(fourth)
        chars = chars + ord(first[0]) + ord(second[-1]) + ord(third[2]) + ord(fourth[-1])
        i = i + 1
    return total * 100000 + chars

import os
import os.path as osp

def shape_env(env):
    out = []
    for k, v in env.items():
        k = os.fsencode(k)
        out.append(k)
    return out

class ShapeBox:
    @staticmethod
    def twice(x):
        return 2 * x

    @classmethod
    def make(cls, x):
        return x + 1

    def __init__(self):
        self.fn = lambda x: x - 1

def shape_module_attr(n):
    t = 0
    for i in range(n):
        t = t + len(osp.join("a", str(i)))
    return t

def shape_static(n):
    b = ShapeBox()
    t = 0
    for i in range(n):
        t = t + b.twice(i)
    return t

def shape_instance_dict(n):
    b = ShapeBox()
    t = 0
    for i in range(n):
        t = t + b.fn(i)
    return t

def shape_classmethod(n):
    b = ShapeBox()
    t = 0
    for i in range(n):
        t = t + ShapeBox.make(i) + b.make(i)
    return t

def shape_closure(n):
    k = 7
    def add(x):
        return x + k
    t = 0
    for i in range(n):
        t = t + add(i)
    return t

def accumulator(start):
    def step(delta):
        nonlocal start
        start += delta
        return -start if delta < 0 else start
    return step

def switch_closures(n):
    a, b = accumulator(10), accumulator(-5)
    for i in range(n):
        fn = a if i < n // 2 else b
        last = fn(-1 if i + 1 == n else 2)
    return a(0) * 1000 + b(0) - last

def shape_with_cells(x):
    y = x * 2
    def inner():
        return y + x
    return inner()

def shape_cells(n):
    t = 0
    for i in range(n):
        t = t + shape_with_cells(i)
    return t

def shape_fsencode(n):
    return len(shape_env({str(i): 1 for i in range(n)}))

class Weighted:
    scale = 3

    def __init__(self, x, y):
        self.x = x
        self.y = y

    @property
    def weight(self):
        return self.x + self.y

    @weight.setter
    def weight(self, value):
        self.y = value - self.x

    def scaled(self, value):
        return value * self.scale

def accessors(n):
    p = Weighted(1, 2)
    t = 0
    for i in range(n):
        p.x = i % 97
        p.weight = p.x + 5
        t = t + p.weight + p.scaled(i % 7)
    return t

class Named(int):
    def __new__(cls, value, name):
        self = super().__new__(cls, value)
        self.name = name
        return self

def named_rows(n):
    items = [Named(i, name) for i, name in enumerate([str(j) for j in range(n)])]
    return sum(items) + len({item.name: item for item in items})

class Slotted:
    __slots__ = ("a", "b")

    def __init__(self):
        self.a = 0
        self.b = 1

def slotted(n):
    s = Slotted()
    t = 0
    for i in range(n):
        s.a = i
        t = t + s.a + s.b
    return t

class Meta(type):
    @classmethod
    def describe(mcls, name, bases):
        return len(name) + len(bases) + (mcls is Meta)

    def __new__(mcls, name, bases, namespace):
        total = 0
        for i in range(200):
            total += mcls.describe(name, bases)
        namespace["total"] = total
        return super().__new__(mcls, name, bases, namespace)

class Counter:
    base = 3

    @classmethod
    def bump(cls, value):
        return value + cls.base

    @staticmethod
    def twice(value):
        return value * 2

class SubCounter(Counter):
    base = 5

def classmethod_receivers(n):
    c = Counter()
    s = SubCounter()
    t = 0
    for i in range(n):
        t += c.bump(i) + s.bump(i) + Counter.bump(i) + SubCounter.bump(i) + s.twice(i)
    return t

def metaclass_total(n):
    total = 0
    for i in range(n):
        total += Meta("Tagged", (), {}).total
    return total

class Adder:
    def __init__(self, k):
        self.k = k

    def __call__(self, x):
        return x + self.k

def callable_instances(n):
    add = Adder(3)
    t = 0
    for i in range(n):
        t = t + add(i)
    return t

def kw_target(a, b=2, c=3):
    return a * b + c

def keyword_calls(n):
    t = 0
    for i in range(n):
        t = t + kw_target(i, c=1) + kw_target(a=i, b=1)
    return t

class Base0:
    def __init__(self, x):
        self.x = x

class Derived0(Base0):
    def __init__(self, x, y):
        super().__init__(x)
        self.y = y

def super_inits(n):
    t = 0
    for i in range(n):
        d = Derived0(i, 2)
        t = t + d.x + d.y
    return t

class Grid:
    def __init__(self, n):
        self.cells = [0] * n

    def __getitem__(self, i):
        return self.cells[i]

    def __setitem__(self, i, v):
        self.cells[i] = v

def grid_items(n):
    g = Grid(8)
    t = 0
    for i in range(n):
        g[i & 7] = i
        t = t + g[(i + 3) & 7]
    return t

class Vec:
    def __init__(self, x, y):
        self.x = x
        self.y = y

    def __add__(self, other):
        return Vec(self.x + other.x, self.y + other.y)

    def __eq__(self, other):
        return self.x == other.x and self.y == other.y

    def __radd__(self, other):
        return Vec(self.x + other, self.y + other)

def vec_ops(n):
    v = Vec(0, 0)
    one = Vec(1, 2)
    hits = 0
    for i in range(n):
        v = v + one
        if v == Vec(i + 1, 2 * i + 2):
            hits = hits + 1
        w = 1 + one
        hits = hits + w.x - 2
    return v.x + v.y + hits

def container_calls(n):
    t = 0
    for i in range(n):
        for k, d in enumerate((i, 2, 3)):
            t = t + k * d
        for a, b in zip([1, 2], (i, 4)):
            t = t + a * b
        t = t + len(list((i, 1))) + len(tuple([i]))
        for ch in "ab\u00e9":
            t = t + len(ch)
        m = {}
        m[i] = 1
        for key, value in m.items():
            t = t + key + value
        for key in m:
            t = t + key
    return t

def slice_ops(n):
    work = [3, 1, 4, 1, 5, 9, 2, 6]
    word = "abcdefgh"
    pair = (1, 2, 3, 4)
    t = 0
    for i in range(n):
        k = (i & 7) + 1
        work[:k] = work[:k][::-1]
        t = t + work[0] + len(word[1:k]) + len(pair[::-1]) + sum(work[2:-2:3])
        rest = pair[i & 3:]
        t = t + len(rest)
    return t

def native_methods(n):
    t = 0
    table = {"a": 1, "bb": 2}
    for i in range(n):
        parts = ["x", "y", "z", "w", "v", "u", "s", "r", "q", "p"]
        t = t + len("-".join(parts)) + len(" a b ".strip().split(" "))
        acc = [i]
        acc.extend((1, 2))
        acc.insert(0, None)
        t = t + acc.pop() + len(acc)
        for key, value in table.items():
            t = t + len(key) * value
        for key in table.keys():
            t = t + len(key)
        k = i & 3
        add = lambda x: x + k
        t = t + add(1) + sum(v * k for v in (1, 2))
    return t

def kinds(n):
    t = 0
    values = [None, True, "s", 3, 2.5, [1], {"k": 1}]
    for i in range(n):
        v = values[i % 7]
        if isinstance(v, bool):
            t = t + 1
        elif isinstance(v, str):
            t = t + 2
        elif isinstance(v, (int, float)):
            t = t + len(str(v))
        elif isinstance(v, list):
            t = t + 5
        if v == "s" or v != "x":
            t = t + 1
    return t

def row_ends(n):
    t = 0
    xs = [1, 2, 3, 4]
    ys = (10, 20)
    for i in range(n):
        for k, d in enumerate((i, 2, 3)):
            t = t + k * d
        it = iter(xs)
        for a, b in zip(it, ys):
            t = t + a * b
        t = t + next(it)
    return t

def gen_pairs(n):
    for value in range(n):
        if value % 3:
            yield from (value, value + 1)

def set_churn(n):
    seen = set()
    t = 0
    for i in range(n):
        seen.add(i)
        if i % 2:
            seen.remove(i)
        seen.discard(i + 1000)
        t = t + len(seen)
    for v in gen_pairs(n):
        t = t + v
    return t

def rev_prefix(n):
    total = 0
    for i in range(n):
        l = [0, 1, 2, 3, 4, 5, 6, 7]
        k = i % 12 - 2
        l[:k] = l[:k][::-1]
        for j in range(8):
            total = (total * 31 + l[j] * (j + 1)) % 1000003
    return total

def rev_overlap(n):
    total = 0
    for i in range(n):
        l = [10, 11, 12, 13, 14]
        l[1:3] = l[0:2][::-1]
        a = i % 4
        l[a:a + 2] = l[a + 1:a + 3][::-1]
        for j in range(len(l)):
            total = (total * 31 + l[j] * (j + 1)) % 1000003
    return total

def rev_copies(n):
    total = 0
    t = (1, 2, 3, 4, 5, 6)
    s = "abcdefgh"
    for i in range(n):
        a = i % 7
        x = t[a:][::-1]
        y = s[1:a][::-1]
        z = list(t)
        z[:] = z[::-1]
        total = (total * 31 + len(x) + sum(x) + len(y) + z[0]) % 1000003
        if y:
            total = (total + ord(y[0])) % 1000003
    return total

def rev_kept(n):
    total = 0
    for i in range(n):
        l = [1, 2, 3, 4, 5]
        r = l[:3][::-1]
        l[:3] = r
        r.append(i)
        total = (total * 31 + l[0] + len(r) + r[-1]) % 1000003
    return total

def rev_bad(n):
    l = [1, 2, 3]
    k = 2
    for i in range(n):
        if i == n - 1:
            k = 1.5
        l[:k] = l[:k][::-1]
    return l

def rev_bad_caught(n):
    try:
        rev_bad(n)
    except TypeError as error:
        return len(str(error)) * 1000 + (str(error) == "slice indices must be integers or have an __index__ method")
    return 0

def rev_flip(n):
    l = [0, 1, 2, 3, 4, 5, 6, 7]
    total = 0
    for i in range(n):
        k = i % 12 - 2
        l[:k] = l[:k][::-1]
        total = total * 3 + l[0] + l[7]
        total = total % 1000003
    return total

def rev_constant(n):
    l = [0, 1, 2, 3, 4, 5, 6, 7]
    for i in range(n):
        l[:5] = l[:5][::-1]
    return l[0] * 10 + l[4]

def small_copies(n):
    l, t = [1, 2, 3, 4, 5, 6], (1, 2, 3, 4, 5, 6)
    total = 0
    for i in range(n):
        a = l[1:4]
        b = t[1:4]
        total = total + a[0] + b[1]
    return total

def rev_tail(n):
    l = [5, 6, 7, 8, 9]
    total = 0
    for i in range(n):
        x = l[i % 6 - 1:][::-1]
        total = total + len(x) * 10 + x[0]
    return total

class Rng:
    def __init__(self):
        self.state = 12345

    def next(self):
        self.state = (1664525 * self.state + 1013904223) % 4294967296
        return self.state

def modular_pair(seed):
    a, b = 0, seed
    for _ in range(35):
        a, b = b, (a + b) % 29
    return b

def big_lcg(n):
    rng = Rng()
    total = 0
    for _ in range(n):
        total = (total + rng.next()) % 1000000007
    return total

def big_factorial(n):
    acc = 1
    digits = 0
    for i in range(1, n + 1):
        acc = acc * i
        digits = digits + acc % 10
    return digits + acc % 1000003

def big_mixed(n):
    big = 2 ** 60 + 7
    total = 0
    for i in range(n):
        x = big + i
        y = x * 3 - big
        q = y // -7
        r = y % -7
        s = (-y) // 5
        t = (-y) % 5
        total = (total + q % 1000 + r + s % 1000 + t) % 1000003
    return total

def big_shifts(n):
    total = 0
    for i in range(n):
        v = 1 << (40 + i % 30)
        w = v >> (i % 50)
        u = (v | 12345) ^ (w & 0xffff)
        total = (total + u % 99991 + w % 97) % 1000003
    return total

def big_compare(n):
    hits = 0
    limit = 2 ** 50
    for i in range(n):
        x = 2 ** 49 * (i % 4)
        if x > limit:
            hits = hits + 1
        if x == 2 ** 50:
            hits = hits + 10
        hits = hits + (x < limit)
    return hits

def big_remainder_order(n):
    modulus = 0x400000000000000000000000000000003
    divisors = (modulus, -modulus)
    hits = 0
    for i in range(n):
        x = 0x1000000000000000000000000000000000000000000000 + i
        positive = x % modulus
        negative = x % -modulus
        variable = x % divisors[i & 1]
        if positive < 0 or 0 < negative:
            return -1
        hits += (0 < positive) + (negative < 0) + (variable < 0)
    return hits

def big_mulmod(n):
    p = 2 ** 256 - 2 ** 32 - 977
    moduli = (p, -p, p, 2 ** 255 - 19)
    x = 55066263022277343669578718895168534326250603453777594175500187360389116729240
    total = 0
    for i in range(n):
        m = moduli[i % 4]
        y = -x if i & 2 else x + i
        x = x * y % m
        z = (x - 5) ** 2 % m
        total = (total + x % 1000003 + z % 997) % 1000003
        if i % 25 == 24:
            x = 12345 + i
    return total

def big_float(n):
    total = 0.0
    for i in range(n):
        x = 3 ** 40 + i
        total = total + float(x) / 1e18 + x / 3 ** 39
    return int(total * 1000)

def wide_float_peer(n):
    base = 1 << 53
    total = 0.0
    for i in range(n):
        x = base + i
        # Round the operand once, before subtracting, even halfway between floats.
        total += x - 9007199254740992.0
    return total

def wide_float_to_int(n):
    base = 1 << 53
    total = 0
    for i in range(n):
        if i == 64:
            base = 1 << 64
        exact = base + (i & 3)
        x = float(exact)
        rounded = int(x)
        total += (rounded - exact) + (rounded == exact) + int(i + 0.5)
        assert math.trunc(x) == rounded
    return total

def wide_truth(n):
    hits = 0
    for i in range(n):
        x = 36028797018963969 * (n - 1 - i)
        if x is None:
            return -1
        if x:
            hits += 1
    return hits

def wide_edges(n):
    values = ((1 << 53) + 1, -(1 << 63), 1 << 90, -(1 << 46))
    for i in range(n):
        x = values[i % 4]
        assert +x is x
        flipped = ~x
        alias = flipped
        assert flipped is alias and flipped == -x - 1
        if i % 4 == 0:
            # An int/float comparison is exact; integer true division rounds the ratio.
            assert x != 9007199254740992.0
            assert x / 3 == 3002399751580331.0
    return n

def string_value_eq(n):
    words = ("alpha", "omega")
    hits = 0
    for i in range(n):
        w = words[i & 1]
        equal = w == "alpha"
        unequal = w != "omega"
        hits += equal + unequal
    return hits

def indexed_character_eq(n):
    a = "a\0\xe9\xff"
    b = "aX\xe9Y"
    hits = 0
    for i in range(n):
        j = i & 3
        x = a[j if i < 80 else j - 4]
        y = b[j]
        if x != y:
            hits += 2
        hits += x == y
    return hits

def bool_invert_warnings(n):
    import warnings
    flags = (True, False)
    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter("always", DeprecationWarning)
        for i in range(n):
            value = flags[i & 1]
            result = ~value
    return len(caught)

def reflected_value_exit(n):
    class Reflected:
        def __init__(self):
            self.calls = 0
        def __gt__(self, other):
            self.calls += 1
            return other + 11
    probe = Reflected()
    values = (2, probe)
    total = 0
    for i in range(n):
        item = values[i == n - 1]
        # A constant-left value comparison, not a branch or a truth conversion.
        result = 1 < item
        total += result
    return total * 10 + probe.calls

def inner_values(k):
    for v in range(k):
        yield v * 2

def flatten(n):
    for i in range(n):
        yield from inner_values(i % 4)

def pipeline_total(n):
    total = 0
    for v in flatten(n):
        total = total + v
    return total

def chain_gen(n):
    def source(m):
        for i in range(m):
            yield i
    def doubled(src):
        for v in src:
            yield v + v
    def keep(src):
        for v in src:
            if v % 3:
                yield v
    total = 0
    for v in keep(doubled(source(n))):
        total = total + v
    return total

def str_chains(n):
    words = ("alpha", "beta", "", "delta")
    total = 0
    for i in range(n):
        a = words[i % 4]
        b = words[(i + 1) % 4]
        joined = a + ":" + b + "!"
        tail = a + b
        same = (b + "") is b
        total = total + len(joined) * 3 + len(tail) + same + ord(joined[-1])
    return total

def str_joins(n):
    words = ("red", "", "blue")
    total = 0
    for i in range(n):
        a = words[i % 3]
        b = words[(i + 2) % 3]
        line = "-".join((a, b, "end"))
        pair = ", ".join((b, a))
        total = total + len(line) * 7 + len(pair) + ord(line[-1])
    return total

def items_fresh(n):
    t = 0
    for i in range(n):
        m = {}
        m[i] = 1
        for key, value in m.items():
            t = t + key + value
        for key in m:
            t = t + key
    return t

def items_shared(n):
    d = {i: i * 2 for i in range(8)}
    t = 0
    for _ in range(n):
        for k, v in d.items():
            t += k * v
    return t

def items_edges(n):
    t = 0
    empty = {}
    grow = {0: 1}
    for i in range(n):
        for k, v in empty.items():
            t = t + 1000
        for k, v in grow.items():
            t = t + k + v
        if i % 7 == 0:
            grow[len(grow)] = i
        for k, v in reversed(grow.items()):
            t = t + k * 3 - v
    return t + len(grow)

def items_mutated(n):
    t = 0
    for i in range(n):
        d = {0: 1, 1: 2}
        try:
            for k, v in d.items():
                d[k + 10] = v
                t = t + v
        except RuntimeError as error:
            t = t + len(str(error))
    return t

class BuiltSignal(Exception):
    pass

def exc_build(n):
    t = 0
    for i in range(n):
        e = BuiltSignal(i, "x")
        k = KeyError(i)
        v = ValueError()
        t = t + e.args[0] + len(e.args) + k.args[0] + len(v.args)
        for x in iter((i % 11,)):
            t = t + x
        for c in iter("ab"):
            t = t + len(c)
    return t

def nexts(n):
    t = 0
    for i in range(n):
        it = iter((i % 11, 2))
        t = t + next(it) * 3 + next(it)
        r = iter(range(i % 5 + 1))
        t = t + next(r)
    return t

def joined_scalars(n):
    words = ["ab", "b"] * 8
    t = 0
    for i in range(n):
        line = " ".join(words)
        t += len(line.upper().split()) + line.count("a")
    return t

def joined_mutation(n):
    words = ["ab", "b"] * 8
    alias = words
    choices = ("b", "x a", None)
    t = 0
    for i in range(n):
        # A normal item store, no resize; the recorded trace stores through an alias.
        alias[7] = choices[i // 32]
        try:
            line = " ".join(words)
        except TypeError:
            return t
        t += len(line.upper().split()) + line.count("a")
    return -1

def joined_identity(n):
    words = ("ab", "b") * 8
    keep = []
    for i in range(n):
        line = " ".join(words)
        same = line
        if i == 20 or i == 40:
            # The branch exit must restore both aliases to one fresh object.
            keep.append((line, same))
    first, second = keep
    if first[0] is not first[1] or second[0] is not second[1] or first[0] is second[0]:
        return 0
    # Also force allocation *on* the trace. Contents are identical, identities aren't.
    for i in range(n):
        keep.append(" ".join(words))
    for i in range(3, len(keep)):
        if keep[i] is keep[i - 1] or keep[i] != first[0]:
            return 0
    return 1

def escaping(n):
    xs = list(range(n))
    keep = []
    for p in enumerate(xs):
        keep.append(p)
    t = 0
    for a, b in keep:
        t = t + a + b
    return t

def enumerated(n):
    xs = list(range(n))
    t = 0
    for p in enumerate(xs):
        t = t + p[0]
    return t

def kw_only(a, b=2, *, c=3):
    return a + b + c

def kw_only_calls(n):
    t = 0
    for i in range(n):
        t = t + kw_only(i, c=1) + kw_only(i) + kw_only(i, 5, c=i)
    return t

def fixed_kw_reader(**kw):
    return kw['x'] + kw['y']

def fixed_match_reader(subject):
    match subject:
        case {'y': b, 'x': a}:
            return a + b
    return -1

def fixed_dict_paths(n):
    total = 0
    for i in range(n):
        total += fixed_kw_reader(x=i, y=3)
        total += fixed_kw_reader(**{'x': i, 'y': 3})
        total += fixed_match_reader({'x': -1, 'y': 3, 'x': i})
    return total

def observed_literal(n):
    total = 0
    for i in range(n):
        d = {'x': i}
        total += d['x']
    return total

def incremental_python_shapes(n):
    total = 0
    for i in range(n):
        d = {}
        d['left'] = i
        d['right'] = i + 1
        if i == 77:
            assert list(d.items()) == [('left', 77), ('right', 78)]
            del d['left']
            d['left'] = i
            assert list(d) == ['right', 'left']
        total += d['left'] + d['right']
    return total

def dict_layout_changes(n):
    d = dict()
    d['x'] = 1
    total = 0
    for i in range(n):
        if i == 64:
            d = {'x': 2}
        elif i == 96:
            # Keep the compact allocation but give it external ordinary metadata.
            del d['x']
        elif i == 128:
            d['x'] = 4
        total += len(d)
        if d:
            total += d['x']
    return total

def fixed_dict_checkpoint(d, alias, i):
    if i == 55:
        assert d is alias
        assert list(d) == ['y', 'x']
        assert alias['y'] is d['x']
        return alias['y'][0]
    return 0

def fixed_dict_gc(n):
    retained = []
    total = 0
    for i in range(n):
        v = [i]
        d = {'y': v, 'x': v}
        total += fixed_dict_checkpoint(d, d, i)
        retained.append({'v': v})
    return total + retained[0]['v'][0] + retained[-1]['v'][0]

def star_params(a, *args, k=1, **kw):
    return a + len(args) + k + len(kw)

def star_param_calls(n):
    t = 0
    for i in range(n):
        t = t + star_params(i, 1, 2) + star_params(i, k=2, z=3) + star_params(i)
    return t

class KwHolder:
    def m(self, a, b=2, *, c=3):
        return a * b + c

def bound_kw_calls(n):
    m = KwHolder().m
    t = 0
    for i in range(n):
        t = t + m(i, c=1) + m(a=i, b=3) + m(i)
    return t

def star_calls(n):
    args = (1, 2)
    t = 0
    for i in range(n):
        t = t + kw_only(*(i, 1)) + kw_only(*args) + star_params(*(i, 2, 3)) + star_params(i, *args)
    return t

def forward(*args, **kwargs):
    return kw_only(*args, **kwargs)

def dict_star_calls(n):
    kw = {'c': 4}
    t = 0
    for i in range(n):
        t = t + kw_only(i, **kw) + forward(i, c=2) + forward(i, 3)
    return t

def kwdefault_reads(n):
    t = 0
    for i in range(n):
        t = t + kw_only(i)
        if i == n // 2:
            kw_only.__kwdefaults__['c'] = 10
    kw_only.__kwdefaults__['c'] = 3
    return t

G = 5

def global_churn(n):
    g = globals()
    g['G'] = 5
    t = 0
    i = 0
    while i < n:
        t = t + G
        del g['G']
        g['_churn'] = i
        g['G'] = i
        del g['_churn']
        i = i + 1
    return t

def reducers(n):
    xs = [3, 1, 2]
    t = 0
    for i in range(n):
        t += min(x + i for x in xs) + max(x * 2 for x in xs)
        t += len(sorted(x - 3 for x in xs))
    return t

class BoundSignal(Exception):
    pass

def bound_raise(v):
    raise BoundSignal(v)

def bound_args(n):
    t = 0
    for i in range(n):
        try:
            bound_raise(i % 7)
        except BoundSignal as error:
            t += error.args[0]
    return t

def backwards(n):
    xs = [1, 2, 3, 4]
    t = 0
    for i in range(n):
        for x in reversed(xs):
            t += x * i
    return t

def all_marked(vs, m):
    return all(v == m or v > 5 for v in vs)

def nested_all(n):
    vs = [1, 1, 7]
    t = 0
    for i in range(n):
        t += all_marked(vs, 1)
    return t

class Link:
    def __init__(self, nxt):
        self.nxt = nxt

class Empty:
    def __len__(self):
        return 0

class Toggle:
    pass

def never(self):
    return False

def link_ok(node):
    if node.nxt:
        return 1
    return 0

def plain_truth(n):
    tail = Link(None)
    head = Link(tail)
    t = 0
    for i in range(n):
        if head.nxt and head:
            t += 2
        if not tail.nxt:
            t += 1
        t += link_ok(head)
    return t

def str_truth(n):
    words = ["a", "", "bc", ""]
    t = 0
    for i in range(n):
        w = words[i & 3]
        if w:
            t += 1
        if not w:
            t += 10
    return t

def truth_gains_bool(n):
    o = Toggle()
    t = 0
    for i in range(n):
        if i == n - 50:
            Toggle.__bool__ = never
        if o:
            t += 1
    del Toggle.__bool__
    return t

def truth_changes_class(n):
    o = Toggle()
    t = 0
    for i in range(n):
        if i == n - 50:
            o.__class__ = Empty
        if o:
            t += 1
    return t

def triple(v):
    return v * 3

def is_odd(v):
    return v % 2 == 1

def mapped(n):
    t = 0
    for v in map(triple, range(n)):
        t = t + v
    return t

def filtered(n):
    t = 0
    for v in filter(is_odd, list(range(n))):
        t = t + v
    return t
"#;

/// The configuration: JIT on, loops hot after a few iterations (every site has specialised
/// by then: sites specialise at their first execution).
fn config() -> VmConfig {
    VmConfig {
        driver: Driver::Threaded,
        jit: true,
        hot: true,
        jit_hotloop: 3,
        hash_seed: Some(0),
        native_stack_bytes: 1 << 20,
        stack_bytes: 1 << 20,
        ..VmConfig::default()
    }
}

/// The pending exception, as text.
fn pending(vm: &mut VmThread) -> String {
    let exception = vm.rt.take_exception();
    format!("{exception:?}")
}

/// An interpreter with builtins and an engine, after running [`SOURCE`] as `__main__`.
struct Fixture {
    /// The interpreter.
    interpreter: Box<Interpreter>,
    /// The module's globals.
    globals: Value,
}

impl Fixture {
    /// Starts the interpreter, installs builtins and the engine without a backend (finished
    /// recordings are kept for inspection), runs [`SOURCE`].
    fn new() -> Self {
        Self::start(false)
    }

    /// As [`Self::new`], with the real backend when `backend` (traces are compiled and run).
    fn start(backend: bool) -> Self {
        let mut interpreter =
            Interpreter::new(config()).unwrap_or_else(|error| panic!("start-up: {error}"));
        let vm = interpreter.main_context_mut();
        builtins::install(vm).unwrap_or_else(|_| panic!("builtins: {}", pending(vm)));
        let installed = if backend {
            jit::install(vm)
        } else {
            jit::engine::install_without_backend(vm)
        };
        assert!(installed, "the configuration asks for an engine");
        Self::load(interpreter)
    }

    /// Runs [`SOURCE`] as `__main__` in `vm` (builtins and an engine installed).
    fn load(mut interpreter: Box<Interpreter>) -> Self {
        let vm = interpreter.main_context_mut();
        let unit = vm::source::compile(
            vm,
            SOURCE.as_bytes(),
            "<record_access>",
            &compiler::Options::default(),
        )
        .unwrap_or_else(|_| panic!("compile: {}", pending(vm)));
        let code = vm.load_code(&unit).expect("load");
        let globals = dict::new(&mut vm.rt).expect("globals");
        let namespace = Gc::<Dict>::downcast(globals).expect("dict");
        let key = vm.rt.name(Name::DunderName);
        let name = intern::intern_static(&mut vm.rt, "__main__").expect("name");
        dict::setitem(&mut vm.rt, namespace, key, name).expect("module name");
        let builtins = vm.builtins();
        let module = function::new(vm, code, globals, builtins).expect("module function");
        call::run_with_locals(vm, module, globals)
            .unwrap_or_else(|_| panic!("run: {}", pending(vm)));
        // The module body's own loops (none) and class body leave nothing recorded.
        let mut fixture = Self {
            interpreter,
            globals,
        };
        fixture.recorder().take_finished();
        fixture
    }

    /// Calls the module function `name` with the int `n`.
    fn call(&mut self, name: &'static str, n: i64) -> Value {
        let namespace = Gc::<Dict>::downcast(self.globals).expect("dict");
        let key =
            intern::intern_static(&mut self.interpreter.main_context_mut().rt, name).expect("key");
        let function = dict::lookup(&mut self.interpreter.main_context_mut().rt, namespace, key)
            .expect("lookup")
            .expect("defined");
        let n = Value::int(n).expect("immediate");
        call::call_python(
            self.interpreter.main_context_mut(),
            function,
            &[n],
            Value::NONE,
        )
        .unwrap_or_else(|_| panic!("{name}: {}", pending(self.interpreter.main_context_mut())))
    }

    /// The engine's recorder.
    fn recorder(&mut self) -> &TraceRecorder {
        // SAFETY: the interpreter, and so its engine, lives as long as the fixture.
        let engine = unsafe { Engine::of(self.interpreter.main_context_mut()) }
            .expect("an engine is registered");
        engine
            .compiler()
            .expect("the recorder is registered")
            .as_any()
            .downcast_ref::<TraceRecorder>()
            .expect("the compiler is the trace recorder")
    }

    /// Runs `name(n)`, checks its result against `expected` and returns the dumps of the
    /// traces finished meanwhile, each checked by [`check`].
    fn traces(&mut self, name: &'static str, n: i64, expected: Value) -> Vec<String> {
        // Importing the JS module can record loops in the runtime's initialization code.
        self.recorder().take_finished();
        let result = self.call(name, n);
        assert_eq!(result, expected, "{name}({n})");
        let finished = self.recorder().take_finished();
        assert!(!finished.is_empty(), "{name}: a loop was recorded");
        finished.iter().map(check).collect()
    }
}

/// Verifies `trace` against the helper table and round-trips its dump; the dump.
fn check(trace: &Finished) -> String {
    let text = dump::dump(&trace.ir);
    verify::verify(&trace.ir, Some(jit::helpers::table()))
        .unwrap_or_else(|error| panic!("verify: {error:?}\n{text}"));
    let parsed = parse::parse(&text).unwrap_or_else(|error| panic!("parse: {error:?}\n{text}"));
    assert_eq!(dump::dump(&parsed), text, "dump and parse round trip");
    text
}

/// Asserts that one of `traces` contains every one of `needles` and no `CALLG`. A call
/// (`call:name`) is a whole word: one helper's name may start with another's.
fn assert_lowered(name: &str, traces: &[String], needles: &[&str]) {
    let holds = |text: &str, needle: &str| {
        if needle.starts_with("call:") {
            text.split_whitespace().any(|word| word == needle)
        } else {
            text.contains(needle)
        }
    };
    let found = traces
        .iter()
        .any(|text| needles.iter().all(|needle| holds(text, needle)) && !text.contains("CALLG"));
    assert!(
        found,
        "{name}: no trace holds {needles:?} without CALLG:\n{}",
        traces.join("\n")
    );
}

/// The word offsets of the instructions the trace `text` (a dump) steps through `CALLG`.
fn callg_pcs(text: &str) -> Vec<u32> {
    let constants: std::collections::HashMap<&str, u32> = text
        .lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            let (Some("k"), Some(name), Some("u32"), Some("K32"), Some(value)) = (
                words.next(),
                words.next(),
                words.next(),
                words.next(),
                words.next(),
            ) else {
                return None;
            };
            Some((name, value.parse().ok()?))
        })
        .collect();
    text.lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace().skip_while(|word| *word != "CALLG");
            words.next()?;
            constants.get(words.next()?).copied()
        })
        .collect()
}

/// An immediate int.
const fn int(value: i64) -> Value {
    Value::int(value).expect("immediate")
}

#[test]
fn js_self_cell_read_skips_the_immutable_closure_chain() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/self_cell.js");
    let mut fixture = Fixture::new();
    let vm = fixture.interpreter.main_context_mut();
    let module = vm::import::load_ts_module(vm, &path, "self_cell")
        .unwrap_or_else(|_| panic!("load self_cell: {}", pending(vm)));
    let module = Gc::<vm::module::Module>::downcast(module).expect("module");
    fixture.globals = vm::module::namespace(module).value(&vm.rt);
    let traces = fixture.traces("run", 100, int(100));
    assert_lowered("JS self cell", &traces, &["cell.contents"]);
    assert!(
        traces.iter().all(|trace| !trace.contains("func.closure")),
        "trace should keep the guarded cell load but not fetch the closure tuple: {traces:?}"
    );
}

#[test]
fn js_recursive_class_cells_stay_specific_to_each_closure_and_binding() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/self_cell.js");
    let mut fixture = Fixture::start(true);
    let vm = fixture.interpreter.main_context_mut();
    let module = vm::import::load_ts_module(vm, &path, "self_cell")
        .unwrap_or_else(|_| panic!("load self_cell: {}", pending(vm)));
    let module = Gc::<vm::module::Module>::downcast(module).expect("module");
    fixture.globals = vm::module::namespace(module).value(&vm.rt);
    assert_eq!(fixture.call("classCells", 100), int(558));
}

#[test]
fn instance_initializer_preserves_identity_edges_and_throw_state() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/instance_image.js");
    let mut fixture = Fixture::start(true);
    let vm = fixture.interpreter.main_context_mut();
    let module = vm::import::load_ts_module(vm, &path, "instance_image")
        .unwrap_or_else(|_| panic!("load instance_image: {}", pending(vm)));
    let module = Gc::<vm::module::Module>::downcast(module).expect("module");
    fixture.globals = vm::module::namespace(module).value(&vm.rt);
    assert_eq!(fixture.call("run", 2400), int(2_905_680));
    fixture.interpreter.main_context_mut().rt.heap().verify().expect("initialized fields");
}

#[test]
fn js_snapshots_require_inputs_but_not_unchanged_or_write_only_slots() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/snapshot_flag.js");
    let mut fixture = Fixture::new();
    let vm = fixture.interpreter.main_context_mut();
    let module = vm::import::load_ts_module(vm, &path, "snapshot_flag")
        .unwrap_or_else(|_| panic!("load snapshot_flag: {}", pending(vm)));
    let module = Gc::<vm::module::Module>::downcast(module).expect("module");
    fixture.globals = vm::module::namespace(module).value(&vm.rt);
    fixture.recorder().take_finished();
    assert_eq!(fixture.call("sum", 100), int(100));
    let mut checked = false;
    for trace in fixture.recorder().take_finished() {
        let ir = &trace.plain;
        for r in ir.inst_refs() {
            let ins = ir.ins(r);
            if ins.op() != jit::ir::IrOp::SLOAD || !ins.t.is_prim()
                || ins.op2 & jit::ir::ops::SLOAD_GC_LOCAL == 0
            {
                continue;
            }
            let code = trace.start.code;
            let sets = code.js_local_sets().expect("eligible JS frame");
            for (n, snap) in ir.snaps().iter().enumerate().filter(|(_, snap)| snap.ins > r) {
                let entries = ir.snap_entries(n as u32);
                if entries.iter().any(|e| e.is_frame()) || snap.is_sync() { continue; }
                let slot = u32::from(ins.op1);
                if sets.index_of(snap.pc).is_some_and(|row| sets.needs_input(row, slot)) {
                    checked = true;
                    assert!(!entries.iter().any(|e| !e.is_store() && e.slot() == slot),
                        "snapshot at pc {} reinstalls an unchanged boolean", snap.pc);
                }
                assert!(!entries.iter().any(|e| !e.is_store() && e.value() == r),
                    "a guard-only SLOAD has no register for an exit to restore");
            }
        }
    }
    assert!(checked, "expected a snapshot with a live guarded fixed boolean");

    assert_eq!(fixture.call("firstCharCount", 100), int(50));
    let mut saw_output = false;
    for trace in fixture.recorder().take_finished() {
        let code = trace.start.code;
        let Some(sets) = code.js_local_sets() else { continue };
        for (n, snap) in trace.plain.snaps().iter().enumerate() {
            let entries = trace.plain.snap_entries(n as u32);
            if snap.is_sync() || entries.iter().any(|e| e.is_frame()) { continue; }
            let Some(ins) = code.canon().get(snap.pc as usize) else { continue };
            if ins.op() != Some(abi::Op::JS_GET_ELEM) { continue; }
            let row = sets.index_of(snap.pc).expect("instruction start");
            let dest = ins.a() as u32;
            if sets.contains(row, dest) && !sets.needs_input(row, dest) {
                saw_output = true;
                assert!(!entries.iter().any(|e| !e.is_store() && e.slot() == dest));
            }
        }
    }
    assert!(saw_output, "indexed read must trace after the collecting slice");
}

#[test]
fn js_loop_snapshot_completion_never_reinstalls_a_dead_local() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/literal_shapes.js");
    let mut fixture = Fixture::new();
    let vm = fixture.interpreter.main_context_mut();
    let module = vm::import::load_ts_module(vm, &path, "literal_shapes")
        .unwrap_or_else(|_| panic!("load literal_shapes: {}", pending(vm)));
    let module = Gc::<vm::module::Module>::downcast(module).expect("module");
    fixture.globals = vm::module::namespace(module).value(&vm.rt);
    fixture.recorder().take_finished();
    assert_eq!(fixture.call("literalShapes", 100), int(10500));
    let mut saw_dead = false;
    for trace in fixture.recorder().take_finished() {
        if trace.start.kind != vm::jit_api::AnchorKind::Loop || trace.start.parent.is_some() {
            continue;
        }
        let code = trace.start.code;
        let Some(sets) = code.js_local_sets() else { continue };
        for ir in [&trace.plain, &trace.ir] {
            for (n, snap) in ir.snaps().iter().enumerate() {
                let entries = ir.snap_entries(n as u32);
                if snap.is_sync() || entries.iter().any(|e| e.is_frame()) { continue; }
                let row = sets.index_of(snap.pc).expect("root snapshot at an instruction");
                for slot in 0..code.nlocals() as u32 {
                    if sets.needs_input(row, slot) { continue; }
                    saw_dead = true;
                    assert!(!entries.iter().any(|e| !e.is_store() && e.slot() == slot),
                        "snapshot {n} at pc {} writes dead local {slot}", snap.pc);
                }
            }
        }
    }
    assert!(saw_dead, "expected a snapshot with a dead JS binding");
}

#[test]
fn js_literal_shape_guards_follow_the_receiver_not_the_recorded_dict() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/literal_shapes.js");
    for backend in [false, true] {
        let mut fixture = Fixture::start(backend);
        let vm = fixture.interpreter.main_context_mut();
        let module = vm::import::load_ts_module(vm, &path, "literal_shapes")
            .unwrap_or_else(|_| panic!("load literal_shapes: {}", pending(vm)));
        let module = Gc::<vm::module::Module>::downcast(module).expect("module");
        fixture.globals = vm::module::namespace(module).value(&vm.rt);
        if backend {
            assert_eq!(fixture.call("literalShapes", 100), int(10500));
            let pair = Gc::<Dict>::exact(fixture.call("literalExit", 100)).expect("pair");
            assert_ne!(pair.shape.get(), 0);
            let mut cursor = 0;
            let (a, left) = dict::next_item(pair, &mut cursor).expect("left");
            let (b, right) = dict::next_item(pair, &mut cursor).expect("right");
            for (key, name) in [(a, b"left".as_slice()), (b, b"right".as_slice())] {
                let text = Gc::<objects::string::Str>::exact(key).expect("string key");
                assert_eq!(objects::string::narrow_units(&text), Some(name));
            }
            assert_eq!(left, right, "exit replays the shared child once");
            let child = Gc::<Dict>::exact(left).expect("child");
            assert_ne!(child.shape.get(), 0);
            assert_eq!(dict::next_item(child, &mut 0).expect("x").1, int(99));
            assert_eq!(fixture.call("incrementalShapes", 100), int(10000));
            assert_eq!(fixture.call("dynamicFields", 400), int(26_502));
            fixture.interpreter.main_context_mut().rt.heap().verify().expect("valid compact literals");
        } else {
            let traces = fixture.traces("literalShapes", 100, int(10500));
            assert_lowered("JS literals", &traces, &["NEWCOMPACTDICT", "dict.shape", "dict.inline_values"]);
            assert!(traces.iter().all(|text| !text.contains("dict.entries")),
                "shaped properties must not load a self pointer:\n{}", traces.join("\n"));
            let traces = fixture.traces("incrementalShapes", 100, int(10000));
            assert_lowered(
                "JS shape transitions",
                &traces,
                &["NEWCOMPACTDICT", "call:dict_shape_add", "dict.shape"],
            );
        }
    }
}

/// Asserts that one of `traces` holds every one of `needles` and neither `CALLG` nor a call
/// of any helper named in `helpers`.
fn assert_native(name: &str, traces: &[String], needles: &[&str], helpers: &[&str]) {
    let calls: Vec<String> = helpers.iter().map(|helper| format!("call:{helper}")).collect();
    let found = traces.iter().any(|text| {
        needles.iter().all(|needle| text.contains(needle))
            && !text.contains("CALLG")
            && !text
                .split(|c: char| c.is_whitespace() || c == ',')
                .any(|word| calls.iter().any(|call| call == word))
    });
    assert!(
        found,
        "{name}: no trace holds {needles:?} without CALLG or {helpers:?}:\n{}",
        traces.join("\n")
    );
}

#[test]
fn js_float_remainders_specialize_loaded_divisors() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/js_natives.js");
    for backend in [false, true] {
        let mut fixture = Fixture::start(backend);
        let vm = fixture.interpreter.main_context_mut();
        let module = vm::import::load_ts_module(vm, &path, "js_natives")
            .unwrap_or_else(|_| panic!("load js_natives: {}", pending(vm)));
        let module = Gc::<vm::module::Module>::downcast(module).expect("module");
        fixture.globals = vm::module::namespace(module).value(&vm.rt);
        for name in ["powerOfTwoRemainders", "integerRemainders"] {
            if backend {
                assert_eq!(fixture.call(name, 100), int(100), "{name}");
                assert_eq!(fixture.call(name, 100), int(100), "{name} on compiled code");
            } else {
                let traces = fixture.traces(name, 100, int(100));
                assert_native(name, &traces, &["FPMATH"], &["js_fmod"]);
            }
        }
    }
}

#[test]
fn js_static_methods_follow_class_changes() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/js_natives.js");
    let mut fixture = Fixture::start(true);
    let vm = fixture.interpreter.main_context_mut();
    let module = vm::import::load_ts_module(vm, &path, "js_natives")
        .unwrap_or_else(|_| panic!("load js_natives: {}", pending(vm)));
    let module = Gc::<vm::module::Module>::downcast(module).expect("module");
    fixture.globals = vm::module::namespace(module).value(&vm.rt);
    assert_eq!(fixture.call("classMethods", 100), int(4950));
    assert_eq!(fixture.call("classMethods", 100), int(4950));
    assert_eq!(fixture.call("replaceClassMethod", 0), int(0));
    assert_eq!(fixture.call("classMethods", 100), int(5050));
}

/// Typed array elements (8/16/32-bit integer kinds, `Float64Array`, a subclass, an aliasing
/// view, out-of-range reads and writes, `length`/`byteLength`/`byteOffset`), and the
/// `Math`/array/string leaves load and store natively; compiled, they agree with the
/// interpreter, also across a detach inside the loop, and NaN elements stay signed NaNs.
#[test]
fn js_typed_arrays_and_leaves_lower_natively() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/js_natives.js");
    for backend in [false, true] {
        let mut fixture = Fixture::start(backend);
        let vm = fixture.interpreter.main_context_mut();
        let module = vm::import::load_ts_module(vm, &path, "js_natives")
            .unwrap_or_else(|_| panic!("load js_natives: {}", pending(vm)));
        let module = Gc::<vm::module::Module>::downcast(module).expect("module");
        fixture.globals = vm::module::namespace(module).value(&vm.rt);
        if backend {
            assert_eq!(fixture.call("changingFields", 400), int(2400));
            assert_eq!(fixture.call("rewrittenChild", 150), int(150 * 139));
            // Recursive call sites share a changing receiver and a conditional constant.
            // Frames reconstructed on both arms must retain that invocation's values.
            for n in [100, 81] {
                let expected = (0..n).map(|i| 16 * i + 15 * if i & 1 == 0 { 5 } else { i }).sum();
                assert_eq!(fixture.call("parentValues", n), int(expected));
            }
            assert_eq!(fixture.call("elements", 300), int(300));
            assert_eq!(fixture.call("detaching", 100), int(50050));
            assert_eq!(fixture.call("nans", 100), int(50050));
            assert_eq!(fixture.call("leaves", 300), int(300));
            fixture.interpreter.main_context_mut().rt.heap().verify().expect("valid heap");
            continue;
        }
        let fields = fixture.traces("changingFields", 400, int(2400));
        assert!(fields.iter().any(|trace| trace.contains("obj ILOAD")), "{}", fields.join("\n"));
        let traces = fixture.traces("elements", 100, int(100));
        assert_native(
            "typed elements",
            &traces,
            // The view's bounds are checked per view, or once by the process-wide shrink
            // flag before any buffer shrank (tests in this binary may detach one meanwhile).
            &["jsta.length", "jsta.cell", "backing.data", "XLOAD", "XSTORE", "ABC"],
            &["js_typed_get", "js_typed_set", "js_typed_len"],
        );
        fixture.traces("detaching", 100, int(50050));
        let traces = fixture.traces("nans", 100, int(50050));
        assert!(traces.iter().all(|text| !text.contains("CALLG")), "nans:\n{}", traces.join("\n"));
        assert_native("NaN payloads", &traces, &["flt XLOAD"], &["js_typed_get"]);
        let traces = fixture.traces("leaves", 100, int(100));
        assert_native(
            "JS leaves",
            &traces,
            &["FPMATH", "str.data", "list.len"],
            &["js_leaf", "js_numeric_leaf", "js_array_push", "js_array_pop", "js_extreme_step"],
        );
    }
}

#[test]
fn numeric_comparisons_keep_both_results_live() {
    let mut recorder = Fixture::new();
    assert_lowered("numeric flags", &recorder.traces("numeric_flags", 64, int(1840)),
        &["CMPLT", "CMPLE", "CMPEQ", "CMPNE"]);
    let mut compiled = Fixture::start(true);
    assert_eq!(compiled.call("numeric_flags", 128), int(3680));
}

#[test]
fn python_array_index_observes_scalar_and_exported_writes() {
    let n = 64;
    let mut recorder = Fixture::new();
    let traces = recorder.traces("word32_index", n, int(12 * n));
    assert_lowered("array.index", &traces, &["call:buffer_index_i32", "XSTORE"]);
    drop(recorder);
    let mut compiled = Fixture::start(true);
    assert_eq!(compiled.call("word32_index", n), int(12 * n));
    assert_eq!(compiled.call("word32_index_fallback", n), int(n));
}

#[test]
fn python_array_word_slots_guard_and_preserve_bytes() {
    let n = 64;
    let float_sum = Value::from_f64(n as f64 * 16777216.0);
    let int_sum = int(n * i64::from(i32::MIN) - n * (n - 1) / 2);
    let mut recorder = Fixture::new();
    // The element read back is forwarded from its store: `F32UNPACK (F32PACK x)` folds to
    // `FPMATH x f32`.
    assert_lowered("array('f')", &recorder.traces("word32_floats", n, float_sum),
        &["call:buffer_at", "F32PACK", "XSTORE", "FPMATH"]);
    assert_lowered("array('i')", &recorder.traces("word32_ints", n, int_sum),
        &["call:buffer_at", "XSTORE", "i32 XLOAD"]);
    assert_lowered("array('q')", &recorder.traces("word64_words", n, int(n)),
        &["call:buffer_len", "AREF", "i64 XLOAD", "XSTORE"]);
    drop(recorder);
    let mut compiled = Fixture::start(true);
    assert_eq!(compiled.call("word64_words", n), int(n));
    assert_eq!(compiled.call("word64_guards", n), int(n));
    assert_eq!(compiled.call("signed_view_aliases", n), int(n));
    assert_eq!(compiled.call("word32_floats", n), float_sum);
    assert_eq!(compiled.call("word32_ints", n), int_sum);
    assert_eq!(compiled.call("word32_guards", n), int(n));
}

#[test]
fn globals_attributes_items_and_cells_record_inline() {
    let mut fixture = Fixture::new();
    let traces = fixture.traces("globals_loop", 100, int(300));
    assert_lowered("globals", &traces, &["func.globals", "XLOAD"]);
    let traces = fixture.traces("attrs", 100, int(4950));
    assert_lowered("attrs", &traces, &["hdr.aux", "ISTORE", "ILOAD", "OBAR"]);
    let traces = fixture.traces("items", 100, int(6050));
    assert_lowered(
        "items",
        &traces,
        &["list.items", "tuple.item0", "ABC", "ASTORE"],
    );
    assert!(
        traces
            .iter()
            .filter(|text| text.contains("list.items"))
            .all(|text| !text.contains("OBAR")),
        "an element overwrite must not dirty the whole list: {traces:?}"
    );
    let traces = fixture.traces("mapping", 100, int(4950));
    // The subscription hit is inline. Neither it nor the store steps through CALLG.
    let probed = traces.iter().any(|text| {
        text.contains("DPROBE") && callg_pcs(text).iter().all(|pc| ![5, 7].contains(pc))
    });
    assert!(probed, "mapping: no inline probe:\n{}", traces.join("\n"));
    let traces = fixture.traces("cells", 100, int(4950 + 99));
    assert_lowered("cells", &traces, &["cell.contents", "FSTORE", "OBAR"]);
}

/// Young tuples survive a minor collection solely through the cards dirtied by compiled
/// list and dict stores, including negative list indices and reversed dict insertion order.
#[test]
fn compiled_element_stores_remember_physical_entries() {
    let mut fixture = Fixture::start(true);
    assert_eq!(fixture.call("remembered_items", 2048), int(4096));
}

#[test]
fn dict_get_and_update_share_the_guarded_entry() {
    use jit::ir::{IrOp, IrRef};
    let mut fixture = Fixture::new();
    assert_eq!(fixture.call("dict_update", 100), int(70));
    let finished = fixture.recorder().take_finished();
    // The recording may hold a strip group of several iterations (jit.md §11): each one
    // probes once and updates the entry its `get` loaded.
    let shared_probe = finished.iter().any(|trace| {
        let ir = &trace.plain;
        let probes = ir.inst_refs().filter(|&r| ir.op(r) == IrOp::DPROBE).count();
        let stores: Vec<IrRef> =
            ir.inst_refs().filter(|&r| ir.op(r) == IrOp::ASTORE).collect();
        let shared = stores.iter().all(|&store| {
            ir.inst_refs().any(|load| {
                ir.op(load) == IrOp::ALOAD && ir.ins(load).ref1() == ir.ins(store).ref1()
            })
        });
        let generic = ir.inst_refs().any(|r| {
            ir.op(r) == IrOp::CALLG
                || (ir.op(r) == IrOp::CALLL && ir.ins(r).op2 == jit::helpers::DICT_LOOKUP.0)
        });
        probes > 0 && probes == stores.len() && shared && !generic
    });
    assert!(
        shared_probe,
        "expected one probe and a shared value address per iteration"
    );
}

#[test]
fn dict_collision_churn_inlines_hits_but_not_reinsertion() {
    use jit::helpers::{DICT_DEL, DICT_GET, DICT_SET};
    use jit::ir::IrOp;

    let mut fixture = Fixture::new();
    assert_eq!(fixture.call("dict_collision_churn", 100), int(100));
    let finished = fixture.recorder().take_finished();
    // Per iteration (a strip group records several, jit.md §11): the get's and the deletion's
    // probes, the replacement's and the deletion's two stores, and one insertion call.
    let inline = finished.iter().any(|trace| {
        let ir = &trace.plain;
        let count = |op| ir.inst_refs().filter(|&r| ir.op(r) == op).count();
        let calls = |op, id| {
            ir.inst_refs()
                .filter(|&r| ir.op(r) == op && ir.ins(r).op2 == id)
                .count()
        };
        let iterations = calls(IrOp::CALLS, DICT_SET.0);
        iterations > 0
            && count(IrOp::DPROBE) == 2 * iterations
            && count(IrOp::ASTORE) == 3 * iterations
            && calls(IrOp::CALLL, DICT_GET.0) == 0
            && calls(IrOp::CALLS, DICT_DEL.0) == 0
    });
    assert!(
        inline,
        "expected inline get, replacement and deletion with one insertion call per iteration"
    );
}

#[test]
fn keyword_method_calls_trace_the_native_without_binding() {
    let mut fixture = Fixture::new();
    let traces = fixture.traces("ordered_keyword_calls", 100, int(2));
    assert_lowered("keyword method", &traces, &["call:trace_native"]);
}

#[test]
fn dict_inline_deletion_handles_clean_and_collided_tables() {
    let mut fixture = Fixture::start(true);
    assert_eq!(fixture.call("dict_delete_collision_mode", 100), int(2));
    assert_eq!(fixture.call("dict_delete_wide_bucket", 100), int(3));
}

#[test]
fn dict_probe_retrains_and_takes_mutation_and_equality_exits() {
    let mut fixture = Fixture::start(true);
    assert_eq!(fixture.call("dict_fill_then_update", 2048), int(39));
    // The initial loop assumed `get` missed. Its replacement must be anchored at the same
    // loop, not a side trace that keeps paying the miss-root lookup on the path to each hit.
    // SAFETY: the interpreter and its engine live as long as `fixture`.
    let engine =
        unsafe { Engine::of(fixture.interpreter.main_context_mut()) }.expect("installed engine");
    let installed = u32::try_from(engine.stats().installed).expect("trace count");
    let replaced = (1..=installed)
        .filter_map(|id| engine.trace(id))
        .any(|trace| {
            trace.parent.is_none()
                && trace.snapshots.iter().any(|snap| snap.dict_get_miss)
                && engine
                    .trace_at(trace.code, trace.anchor)
                    .is_some_and(|id| id > trace.id)
        });
    assert!(
        replaced,
        "expected a replacement for the miss-specialised root"
    );
    assert_eq!(fixture.call("dict_reinsert", 100), int(100));
    assert_eq!(fixture.call("dict_probe_exits", 100), int(389));
}

#[test]
fn list_tuple_and_range_iteration_record_inline() {
    let mut fixture = Fixture::new();
    let traces = fixture.traces("iterate_list", 100, int(4950));
    assert_lowered(
        "list",
        &traces,
        &["seqit.sequence", "seqit.index", "list.len", "ABC"],
    );
    let traces = fixture.traces("iterate_tuple", 50, int(1225));
    assert_lowered(
        "tuple",
        &traces,
        &["seqit.sequence", "tuple.len", "tuple.item0"],
    );
    let traces = fixture.traces("ranged", 100, int(4950));
    assert_lowered(
        "range",
        &traces,
        &["rangeit.current", "rangeit.remaining", "ADDOV"],
    );
    let traces = fixture.traces("unpacked", 40, int(21320));
    assert_lowered("unpack", &traces, &["seqit.index", "tuple.len", "ALOAD"]);
}

#[test]
fn whitelisted_builtins_record_as_ir_and_helpers() {
    let mut fixture = Fixture::new();
    let result = fixture.call("leaves", 100);
    // CPython 3.15: `leaves(100).hex()` is `0x1.6c088bf5a4e1cp+13`.
    assert_eq!(
        result.as_f64().to_bits(),
        0x40c6_c088_bf5a_4e1c,
        "leaves(100)"
    );
    let finished = fixture.recorder().take_finished();
    let traces: Vec<String> = finished.iter().map(check).collect();
    assert_lowered(
        "leaves",
        &traces,
        &["FPMATH", "list.len", "ABS", "MIN", "MAX", "call:cos"],
    );
}

#[test]
fn math_fma_rounds_once_and_replays_nonfinite_results() {
    let mut fixture = Fixture::new();
    let expected = Value::from_f64(2.0_f64.powi(-104));
    let traces = fixture.traces("fma_cancellation", 100, expected);
    assert_lowered("fused multiply-add", &traces, &["call:fma", "ABS", "LT"]);
    drop(fixture);
    let mut compiled = Fixture::start(true);
    assert_eq!(compiled.call("fma_cancellation", 100), expected);
    assert_eq!(compiled.call("fma_exits", 100), int(100));
}

#[test]
fn ordinary_allocation_tracks_class_and_metaclass_mutations() {
    let mut fixture = Fixture::new();
    let traces = fixture.traces("allocate_only", 100, int(100));
    assert_lowered("ordinary allocation", &traces, &["NEWOBJ"]);
    drop(fixture);
    let mut compiled = Fixture::start(true);
    assert_eq!(compiled.call("constructor_changes", 100), int(300));
}

#[test]
fn variadic_numeric_and_bounded_string_calls_lower_with_python_guards() {
    let mut fixture = Fixture::new();
    let traces = fixture.traces("variadic_leaves", 100, Value::from_f64(600.0));
    assert_lowered("numeric leaves", &traces, &["FPMATH", "ABS", "MIN", "MAX"]);
    let traces = fixture.traces("bounded_search", 100, int(300));
    assert_lowered(
        "bounded string and sequence search",
        &traces,
        &["call:native_method", "call:seq_index"],
    );
    drop(fixture);
    let mut compiled = Fixture::start(true);
    assert_eq!(compiled.call("variadic_leaves", 100), Value::from_f64(600.0));
    assert_eq!(compiled.call("bounded_search", 100), int(300));
    assert_eq!(compiled.call("native_leaf_exits", 100), int(100));
}

#[test]
fn tail_pop_records_inline() {
    let mut fixture = Fixture::new();
    let traces = fixture.traces("pops", 100, int(4952));
    assert!(
        traces.iter().any(|text| {
            [
                "list.len",
                "list.items",
                "NE",
                "ADD",
                "ALOAD",
                "ASTORE",
                "FSTORE",
            ]
            .iter()
            .all(|op| text.contains(op))
                && !text.contains("call:native_method")
        }),
        "no inline pop in:\n{}",
        traces.join("\n")
    );
}

#[test]
fn inlined_calls_and_container_operations_record_without_fallback() {
    let mut fixture = Fixture::new();
    let traces = fixture.traces("inlined", 100, int(200));
    assert_lowered("inlined", &traces, &["ADDOV"]);
    // Within the list's capacity at recording the append is inline (a full list exits to a
    // side trace); at a full list it is the `list_append` helper.
    let traces = fixture.traces("appends", 100, int(100));
    let appended = traces.iter().any(|text| {
        (text.contains("list.cap") || text.contains("call:list_append")) && !text.contains("CALLG")
    });
    assert!(
        appended,
        "appends: no lowered append:\n{}",
        traces.join("\n")
    );
    let traces = fixture.traces("adds", 100, int(8));
    assert_lowered("adds", &traces, &["call:set_add"]);
    let traces = fixture.traces("deletes", 100, int(0));
    // `del d[i]` of a key the trace can find by identity is an inline `DPROBE` and the
    // entry/bucket stores (no `dict_del` call); the insertion stays `dict_set`.
    assert_lowered("deletes", &traces, &["call:dict_set", "DPROBE"]);
    let probe = "call:set_contains";
    for (name, hits, hash_op) in [
        ("membership", 75, "CONV"),
        ("membership_str", 100, "str.hash"),
    ] {
        let traces = fixture.traces(name, 100, int(hits));
        assert!(
            traces.iter().any(|text| {
                ["hdr.type", "set.cap", "set.entries", "ALOAD", hash_op]
                    .iter()
                    .all(|op| text.contains(op))
                    && !text.contains(probe)
                    && !text.contains("CALLG")
            }),
            "{name}: expected an inline set probe without a helper:\n{}",
            traces.join("\n")
        );
    }
    let traces = fixture.traces("membership_equal_float", 100, int(100));
    assert_lowered("membership_equal_float", &traces, &["hdr.type", probe]);
    let traces = fixture.traces("formatted", 100, int(390));
    assert_lowered("formatted", &traces, &["CLZ", "VSTR"]);
    let traces = fixture.traces("enumerated", 100, int(4950));
    assert_lowered(
        "enumerated",
        &traces,
        &["NEWTUPLE", "seqit.index", "hdr.aux"],
    );
}

#[test]
fn guard_exit_restores_one_cell_per_binding() {
    use abi::{GcHeader, ObjKind};
    use std::{cell::Cell, ptr::NonNull};

    let expected = int(64 * 65 / 2 + 2 + 10); // two frame writes, one closure write
    let mut fixture = Fixture::new();
    assert_eq!(fixture.call("guarded_cells", 64), expected);
    assert!(fixture.recorder().take_finished().iter().any(|trace| {
        trace.ir.inst_refs().any(|r| trace.ir.op(r) == jit::ir::IrOp::NEWCELL
            && jit::ir::sunk::is_sunk(&trace.ir, r))
    }), "the no-capture loop should sink the argument cell");
    drop(fixture);

    let mut compiled = Fixture::start(true);
    assert_eq!(compiled.call("guarded_cells", 64), expected);
    // SAFETY: the fixture owns the running interpreter and engine.
    let engine = unsafe { Engine::of(compiled.interpreter.main_context_mut()) }.expect("installed JIT");
    assert!(engine.stats().installed > 0, "warm-up installed a trace");
    // Warm native code must also stop eliding cells when an observer is installed.
    thread_local! { static CELLS: Cell<usize> = const { Cell::new(0) }; }
    fn allocated(header: NonNull<GcHeader>, _: usize) {
        // SAFETY: the observer receives an object whose header is initialized.
        if unsafe { header.as_ref() }.kind() == ObjKind::Cell {
            CELLS.set(CELLS.get() + 1);
        }
    }
    CELLS.set(0);
    compiled.interpreter.main_context_mut().rt.heap_mut()
        .set_alloc_observer(Some(gc::AllocObserver { allocated, freed: |_| {} }));
    let result = compiled.call("guarded_cells", 64);
    compiled.interpreter.main_context_mut().rt.heap_mut().set_alloc_observer(None);
    assert_eq!(result, expected);
    assert_eq!(CELLS.get(), 64);
}

#[test]
fn passed_bound_method_recovers_one_wrapper_with_its_original_receiver() {
    let expected = int(2336); // sum(range(64)) + 32 * (3 + 7)
    let mut fixture = Fixture::new();
    assert_eq!(fixture.call("bound_callbacks", 64), expected);
    assert!(fixture.recorder().take_finished().iter().any(|trace| {
        let ir = &trace.ir;
        ir.inst_refs().any(|r| ir.op(r) == jit::ir::IrOp::NEWMETHOD && jit::ir::sunk::is_sunk(ir, r))
    }));
    drop(fixture);
    let mut compiled = Fixture::start(true);
    assert_eq!(compiled.call("bound_callbacks", 64), expected);

    // The same installed trace must now expose one bound method per LOAD_ATTR, at its
    // original bytecode. Keep dead wrappers until we inspect their allocation traces.
    // SAFETY: the fixture owns the running interpreter and its engine.
    let engine = unsafe { Engine::of(compiled.interpreter.main_context_mut()) }.expect("installed JIT");
    assert!(engine.stats().installed > 0, "warm-up installed a trace");
    let rt = &mut compiled.interpreter.main_context_mut().rt;
    rt.heap_mut().set_automatic_collection(false);
    vm::tracemalloc::start(rt, 1);
    let result = compiled.call("bound_callbacks", 64);
    let traces = vm::tracemalloc::traces();
    vm::tracemalloc::stop(&mut compiled.interpreter.main_context_mut().rt);
    let line = SOURCE
        .lines()
        .position(|line| line.trim() == "callback = owners[i & 1].apply")
        .expect("bound method source line") + 1;
    let wrappers = traces
        .iter()
        .filter(|(_, size, trace)| {
            *size == size_of::<objects::descr::BoundMethod>()
                && trace.frames.iter().any(|f| {
                    f.filename.as_ref() == "<record_access>" && f.line as usize == line
                })
        })
        .count();
    assert_eq!(result, expected);
    assert_eq!(wrappers, 64, "each LOAD_ATTR allocated its observable wrapper");
    assert_eq!(compiled.call("bound_callbacks", 64), expected);
}

#[test]
fn stable_join_reductions_sink_without_reusing_a_python_string() {
    use jit::ir::IrOp;

    let mut fixture = Fixture::new();
    assert_eq!(fixture.call("joined_scalars", 64), int(1536));
    let traces = fixture.recorder().take_finished();
    assert!(
        traces.iter().any(|trace| {
            let ir = &trace.ir;
            let uses_helper = |id: jit::ir::CallId| {
                ir.inst_refs()
                    .any(|r| ir.op(r).is_call() && ir.ins(r).op2 == id.0)
            };
            ir.inst_refs()
                .any(|r| ir.op(r) == IrOp::NEWSTR && jit::ir::sunk::is_sunk(ir, r))
                && ir.inst_refs().any(|r| {
                    ir.op(r) == IrOp::XLOAD && ir.ins(r).op2 == jit::ir::ops::XLOAD_GUEST
                })
                && uses_helper(jit::helpers::LIST_ITEMS_MATCH)
                && !uses_helper(jit::helpers::STR_SPLIT_COUNT)
                && !uses_helper(jit::helpers::NATIVE_METHOD)
        }),
        "expected a guarded join with both reductions folded"
    );
    drop(fixture);

    let mut compiled = Fixture::start(true);
    compiled
        .interpreter
        .main_context_mut()
        .rt
        .heap_mut()
        .set_stress(gc::Stress::On);
    assert_eq!(compiled.call("joined_mutation", 65), int(32 * (24 + 26)));
    assert_eq!(compiled.call("joined_identity", 64), int(1));
}

/// An unsunk allocation inside a compiled trace (the `enumerate` row escapes into a list) is a
/// collection point: under GC stress every `alloc_tuple` collects while the trace holds the
/// list and the iterators only in registers and spill slots, and every row survives.
#[test]
fn unsunk_allocations_survive_collections_in_compiled_traces() {
    let mut fixture = Fixture::start(true);
    fixture
        .interpreter
        .main_context_mut()
        .rt
        .heap_mut()
        .set_stress(gc::Stress::On);
    // CPython 3.15: escaping(200) == 39800.
    assert_eq!(fixture.call("escaping", 200), int(39_800));
    // Rows fused into the body's UNPACK, rows kept whole, a zip whose second source runs dry
    // first (the first iterator has advanced past the last pair, as in CPython) and an
    // enumerate count leaving the immediate range mid-loop (an overflow exit).
    assert_eq!(fixture.call("fused_rows", 100), int(328_350));
    assert_eq!(fixture.call("unfused_rows", 100), int(9900));
    assert_eq!(fixture.call("zipped", 100), int(50_051));
    assert_eq!(fixture.call("big_count", 100), int(56_100));
    fixture
        .interpreter
        .main_context_mut()
        .rt
        .heap_mut()
        .set_stress(gc::Stress::Off);
}

#[test]
fn enumerate_and_zip_rows_record_inline() {
    let mut fixture = Fixture::new();
    let traces = fixture.traces("unfused_rows", 100, int(9900));
    assert_lowered(
        "unfused",
        &traces,
        &["NEWTUPLE", "seqit.index", "ADDOV", "ASTORE"],
    );
    let traces = fixture.traces("zipped", 100, int(50_051));
    assert_lowered("zip", &traces, &["tuple.len", "seqit.index", "ADDOV"]);
}

/// Calls whose signatures need the binder (a keyword-only parameter, `*args`) are bound at
/// recording and inlined, class calls and bound methods are inlined, a generator loop runs as
/// CPython's, and the string operations of `bench/str_concat.py` lower to helpers.
#[test]
fn refused_calls_classes_generators_and_strings_record_as_specified() {
    let mut fixture = Fixture::new();
    let traces = fixture.traces("opaque", 100, int(5650));
    assert_bound("opaque", &traces, &["KOBJ"]);
    let traces = fixture.traces("classes", 100, int(10_100));
    assert_lowered("classes", &traces, &["NEWOBJ", "hdr.aux"]);
    let traces = fixture.traces("bound", 100, int(700));
    assert_lowered("bound", &traces, &["ADDOV"]);
    assert_eq!(fixture.call("generated", 100), int(4950), "generated(100)");
    let finished = fixture.recorder().take_finished();
    assert!(
        finished
            .iter()
            .map(check)
            .all(|text| !text.contains("call:gen_next")),
        "a generator step never runs as a nested activation"
    );
    let traces = fixture.traces("strings", 100, int(529_034_375));
    assert_lowered(
        "strings",
        &traces,
        &["call:str_plan", "call:str_build", "call:str_join_items", "str.data"],
    );
    // The f-string and the only `%` expression each use STR_PLAN, not STR_MOD.
    assert!(
        traces.iter().any(|text| {
            !text.contains("CALLG")
                && !text.split_whitespace().any(|word| word == "call:str_mod")
                && text
                    .split_whitespace()
                    .filter(|&word| word == "call:str_plan")
                    .count()
                    >= 2
        }),
        "strings: expected both format plans without CALLG or STR_MOD:\n{}",
        traces.join("\n")
    );
    // All four indexed strings in this fixture use inline Latin-1 storage.
    assert!(
        traces
            .iter()
            .all(|text| !text.split_whitespace().any(|word| word == "call:str_item")),
        "strings: Latin-1 indexing through its helper:\n{}",
        traces.join("\n")
    );
    // `ord` uses the loaded code unit directly.
    assert!(
        traces
            .iter()
            .all(|text| !text.split_whitespace().any(|word| word == "call:ord")),
        "strings: ord through its helper:\n{}",
        traces.join("\n")
    );
}

/// The same programs compiled and run (real backend): results as CPython's, and no
/// recording gives up on an iterator outcome.
#[test]
fn opaque_calls_classes_generators_and_strings_run_compiled() {
    let mut fixture = Fixture::start(true);
    let cases: [(&str, i64, i64); 7] = [
        ("opaque", 300, 46_950),
        ("classes", 300, 90_300),
        ("bound", 300, 2100),
        ("generated", 300, 44_850),
        ("nested", 300, 134_550),
        ("strings", 300, 1_587_103_125),
        ("escaping", 200, 39_800),
    ];
    for (name, n, expected) in cases {
        assert_eq!(fixture.call(name, n), int(expected), "{name}({n})");
    }
    let aborts = fixture.recorder().aborts();
    assert!(
        !aborts
            .iter()
            .any(|(_, reason)| *reason == "iterator outcome mismatch"),
        "{aborts:?}"
    );
}

/// Call shapes whose argument windows differ (CPython 3.15 results), compiled and run: a
/// module function through an attribute (`CALL_METHOD` with `NO_SELF`; `os.fsencode` is a
/// closure whose inlining rolls back to an opaque call), a staticmethod through an instance,
/// a function in an instance dict, a classmethod through the class and an instance, a
/// closure over a free variable and a callee with cell variables.
#[test]
fn call_shapes_pass_their_arguments_exactly() {
    let mut fixture = Fixture::start(true);
    let cases = [
        ("shape_fsencode", 300, 300),
        ("shape_module_attr", 300, 1390),
        ("shape_static", 300, 89_700),
        ("shape_instance_dict", 300, 44_550),
        ("shape_classmethod", 300, 90_300),
        ("shape_closure", 300, 46_950),
        ("switch_closures", 100, 110_184),
        ("shape_cells", 300, 134_550),
        ("accessors", 300, 18_195),
        ("classmethod_receivers", 300, 273_900),
        ("metaclass_total", 3, 4200),
        ("vec_ops", 300, 1200),
        ("container_calls", 300, 141_450),
        ("slice_ops", 300, 6452),
        ("native_methods", 300, 12_300),
        ("kinds", 300, 816),
        ("row_ends", 300, 18_600),
        ("set_churn", 300, 82_850),
    ];
    for (name, n, expected) in cases {
        assert_eq!(fixture.call(name, n), int(expected), "{name}({n})");
    }
}

/// Exception instances (a class defined in Python and builtin ones) are built through the
/// class's direct constructor (`new_direct`) and `iter()` of a builtin container is the
/// `new_iter` helper, both without a `CALLG` step; compiled results as CPython's (3.15).
#[test]
fn exceptions_and_iter_construct_directly() {
    let mut fixture = Fixture::new();
    let traces = fixture.traces("exc_build", 100, int(10_795));
    assert_lowered("construction", &traces, &["call:new_direct", "call:new_iter"]);
    let traces = fixture.traces("nexts", 100, int(1685));
    assert_lowered(
        "next of a leaf iterator",
        &traces,
        &["seqit.index", "rangeit.remaining"],
    );
    let mut fixture = Fixture::start(true);
    assert_eq!(
        fixture.call("exc_build", 300),
        int(92_388),
        "exc_build(300)"
    );
    assert_eq!(fixture.call("nexts", 300), int(5064), "nexts(300)");
}

/// `for k, v in d.items()` (a dict item iterator with a row writer, which the interpreter
/// may fuse with the `UNPACK`), a fresh dict per iteration, a shared one, an empty one, one
/// resized between loops, `reversed(d.items())` and a size change during the loop
/// (`RuntimeError`) give CPython's results compiled (CPython 3.15).
#[test]
fn dict_item_loops_match_cpython() {
    let mut fixture = Fixture::start(true);
    let cases: [(&str, i64, i64); 8] = [
        ("items_fresh", 300, 90_000),
        ("items_fresh", 3000, 9_000_000),
        ("items_shared", 300, 84_000),
        ("items_shared", 3000, 840_000),
        ("items_edges", 100, 15_801),
        ("items_edges", 300, 386_313),
        ("items_mutated", 100, 4100),
        ("items_mutated", 300, 12_300),
    ];
    for (name, n, expected) in cases {
        assert_eq!(fixture.call(name, n), int(expected), "{name}({n})");
    }
}

/// An alternating field inside a formatting run stays in its plan rather than
/// exiting back to its start. An int type guard failure restores preceding fields
/// and executes Python truth and formatting protocols exactly once, in order.
#[test]
fn formatted_constant_diamonds_stay_in_the_trace() {
    let mut fixture = Fixture::new();
    let traces = fixture.traces("formatted_choices", 61, int(599));
    assert_lowered("formatted_choices", &traces, &["ALOAD", "CLZ", "VSTR"]);

    let mut fixture = Fixture::start(true);
    assert_eq!(fixture.call("formatted_choices", 601), int(5909));
    // SAFETY: the fixture retains the running interpreter and its engine.
    let stats = unsafe { Engine::of(fixture.interpreter.main_context_mut()) }
        .expect("JIT")
        .stats();
    assert!(stats.installed > 0 && stats.retired == 0, "{stats:?}");
    assert_eq!(fixture.call("formatted_choice_exit", 100), int(12));
}

/// The microbenchmark's named intermediate has no allocation on the trace, but aliases
/// and the final row survive the loop exit. A stored row must not be virtualized.
#[test]
fn format_lengths_only_when_strings_do_not_escape() {
    let mut fixture = Fixture::new();
    let traces = fixture.traces("formatted_length_row", 100, int(1290));
    // Digits counted inline: neither the length helper nor the allocation remains.
    assert!(traces.iter().any(|t| {
        let words: Vec<&str> = t.split_whitespace().collect();
        words.contains(&"CLZ")
            && t.contains("VSTR")
            && !words.contains(&"call:str_plan_len")
            && !words.contains(&"call:str_plan")
    }));
    // A grouped field's length is still the helper's.
    let traces = fixture.traces("formatted_length_padding", 100, int(6900));
    assert_lowered("grouped field", &traces, &["call:str_plan_len", "VSTR"]);
    let traces = fixture.traces("formatted_length_escape", 100, int(7));
    assert_lowered("escaping row", &traces, &["call:str_plan"]);

    let mut fixture = Fixture::start(true);
    assert_eq!(fixture.call("formatted_length_row", 1000), int(13_890));
    // The negative hexadecimal field overshoots width 13 by a grouping separator.
    assert_eq!(fixture.call("formatted_length_padding", 100), int(6900));
    assert_eq!(fixture.call("formatted_length_deopt", 300), int(3000));
    assert_eq!(fixture.call("formatted_length_escape", 300), int(8));
}

/// A chain of `+` on exact strs whose intermediate results die records one `str_build` of
/// every part (one allocation), keeps `+`'s identity rule for empty operands, `str.join` of a
/// tuple the trace built takes its items directly, and both give CPython's results compiled
/// (CPython 3.15).
#[test]
fn string_concatenation_chains_build_once() {
    let mut fixture = Fixture::new();
    let traces = fixture.traces("str_chains", 100, int(6800));
    assert_lowered("concatenation chain", &traces, &["call:str_build"]);
    let traces = fixture.traces("str_joins", 100, int(17_452));
    assert_lowered("join of a built tuple", &traces, &["call:str_join_items"]);
    let mut fixture = Fixture::start(true);
    assert_eq!(
        fixture.call("str_chains", 300),
        int(20_400),
        "str_chains(300)"
    );
    assert_eq!(
        fixture.call("str_joins", 300),
        int(52_300),
        "str_joins(300)"
    );
}

#[test]
fn modular_sum_handles_unreduced_loop_entries() {
    let mut fixture = Fixture::start(true);
    // After the pre-roll the next dividend is seed + seed % 29. Cover both sides of
    // the single-subtraction range, negative dividends, and an overflowing sum.
    for seed in [
        1,
        -29,
        -1,
        -30,
        14,
        29,
        43,
        58,
        Value::INT_MIN,
        Value::INT_MAX,
    ] {
        let (mut a, mut b) = (0, seed);
        for _ in 0..35 {
            (a, b) = (b, (a + b).rem_euclid(29));
        }
        assert_eq!(fixture.call("modular_pair", seed), int(b), "seed {seed}");
    }
}

/// Int arithmetic whose operands or results leave the immediate range records wide `i64`
/// operations or the big-int helpers instead of exiting (an LCG like chaos's `Random.next`), and big-int
/// growth, mixed operands, negative `//`/`%`, shifts, comparisons, conversions to float and
/// nested generator pipelines (`yield from` a generator, generators over generators) give
/// CPython's results compiled (CPython 3.15).
#[test]
fn big_ints_stay_in_the_trace() {
    let mut fixture = Fixture::new();
    // The product leaves the immediate range, and the constant remainder lowers without
    // a `CALLG` step.
    let traces = fixture.traces("big_lcg", 100, int(321_533_577));
    assert_lowered("big-int LCG", &traces, &["UMULH"]);
    // A product only `%` reads, by moduli of both signs and widths, fuses into one call.
    let traces = fixture.traces("big_mulmod", 100, int(425_360));
    assert_lowered("fused product remainder", &traces, &["call:int_mulmod"]);
    let mut fixture = Fixture::start(true);
    let cases: [(&str, i64, i64); 19] = [
        ("big_mulmod", 100, 425_360),
        ("big_mulmod", 300, 545_085),
        ("big_remainder_order", 100, 250),
        ("big_lcg", 100, 321_533_577),
        ("big_lcg", 300, 820_144_685),
        ("big_factorial", 30, 90_330),
        ("big_factorial", 60, 874_058),
        ("big_mixed", 100, 30_176),
        ("big_mixed", 300, 59_672),
        ("big_shifts", 100, 122_855),
        ("big_shifts", 300, 93_176),
        ("big_compare", 100, 325),
        ("big_compare", 300, 975),
        ("big_float", 100, 1_515_766),
        ("big_float", 300, 4_547_299),
        ("pipeline_total", 100, 200),
        ("pipeline_total", 300, 600),
        ("chain_gen", 100, 6534),
        ("chain_gen", 300, 60_000),
    ];
    for (name, n, expected) in cases {
        assert_eq!(fixture.call(name, n), int(expected), "{name}({n})");
    }
}

#[test]
fn python_wide_arithmetic_truth_and_value_equality() {
    let mut fixture = Fixture::new();
    let traces = fixture.traces("wide_float_peer", 100, Value::from_f64(4950.0));
    assert_lowered("mixed float arithmetic", &traces, &["i64.flt"]);
    // Offsets 0..3 at 2**53 round to 0,0,2,4, then all to 0 at 2**64.
    let traces = fixture.traces("wide_float_to_int", 128, int(8080));
    assert_lowered("wide and immediate float conversions", &traces, &["flt.int"]);
    let traces = fixture.traces("wide_truth", 100, int(99));
    assert!(
        traces.iter().any(|text| text.contains("MULOV")
            && !text.contains("call:box_wide")
            && !text.contains("CALLG")),
        "truth and `is None` must not box a wide int:\n{}",
        traces.join("\n")
    );
    let traces = fixture.traces("string_value_eq", 100, int(100));
    // Against a short Latin-1 constant: one 8-byte data load, no `str_eq` call.
    assert_lowered("str equality as a value", &traces, &["i64 XLOAD"]);
    assert!(traces.iter().all(|ir| !ir.contains("call:str_eq")), "{}", traces.join("\n"));
    let chars = fixture.traces("indexed_character_eq", 100, int(150));
    assert_lowered("Latin-1 character equality", &chars, &["u8 XLOAD"]);
    assert!(chars.iter().all(|ir| !ir.contains("call:str_eq")), "{}", chars.join("\n"));

    let mut compiled = Fixture::start(true);
    assert_eq!(compiled.call("wide_float_peer", 100), Value::from_f64(4950.0));
    assert_eq!(compiled.call("wide_float_to_int", 128), int(8080));
    assert_eq!(compiled.call("wide_truth", 100), int(99));
    assert_eq!(compiled.call("wide_edges", 150), int(150));
    assert_eq!(compiled.call("string_value_eq", 101), int(102));
    assert_eq!(compiled.call("indexed_character_eq", 101), int(151));
    assert_eq!(compiled.call("reflected_value_exit", 100), int(1111));
    assert_eq!(compiled.call("bool_invert_warnings", 50), int(50));
}

/// Slice copies reversed and stored back use one native in-place reversal; independent
/// reversed copies still use the reversed-copy helper. Aliases and non-unit slices keep
/// the interpreter's results (CPython 3.15).
#[test]
fn slice_reversals_fuse_into_native_swaps() {
    let mut fixture = Fixture::new();
    let traces = fixture.traces("rev_flip", 100, int(234_779));
    assert_lowered("reverse in place", &traces, &["LREV", "OBAR"]);
    let traces = fixture.traces("rev_constant", 99, int(40));
    assert_lowered("reverse constant prefix", &traces, &["LREV", "OBAR"]);
    let traces = fixture.traces("rev_tail", 100, int(3590));
    assert_lowered("reversed copy", &traces, &["call:slice_rev"]);
    let mut fixture = Fixture::start(true);
    let cases: [(&str, i64, i64); 13] = [
        ("rev_prefix", 100, 797_071),
        ("rev_prefix", 7, 648_214),
        ("rev_prefix", 300, 362_707),
        ("rev_overlap", 100, 743_082),
        ("rev_overlap", 7, 290_883),
        ("rev_overlap", 300, 365_335),
        ("rev_copies", 100, 406_993),
        ("rev_copies", 7, 166_321),
        ("rev_copies", 300, 148_783),
        ("rev_kept", 100, 914_531),
        ("rev_kept", 7, 160_180),
        ("rev_kept", 300, 195_796),
        ("rev_bad_caught", 100, 58_001),
    ];
    for (name, n, expected) in cases {
        assert_eq!(fixture.call(name, n), int(expected), "{name}({n})");
    }
    assert_eq!(fixture.call("rev_flip", 300), int(310_580), "rev_flip(300)");
    assert_eq!(fixture.call("rev_tail", 300), int(10_700), "rev_tail(300)");
    assert_eq!(fixture.call("rev_constant", 99), int(40));
    assert_eq!(fixture.call("rev_constant", 100), int(4));
}

#[test]
fn short_exact_slice_copies_lower_to_allocations_and_item_stores() {
    let mut fixture = Fixture::new();
    let traces = fixture.traces("small_copies", 100, int(500));
    assert_lowered(
        "short unit copies",
        &traces,
        &["NEWLIST #3", "NEWTUPLE #3", "ASTORE"],
    );
}

#[test]
fn compiled_short_slice_copies_preserve_list_and_tuple_values() {
    let mut fixture = Fixture::start(true);
    assert_eq!(fixture.call("small_copies", 300), int(1500));
}

/// Property getters and setters inline as frames above the loop frame, and a method load
/// through an instance with a `__dict__` field (the `NoDict` shadow check) is a constant
/// behind the field's `UNBOUND` guard (CPython 3.15 result).
#[test]
fn property_accessors_inline_as_frames() {
    let mut fixture = Fixture::new();
    let traces = fixture.traces("accessors", 100, int(6044));
    assert_lowered("accessors", &traces, &["type.version", "hdr.aux"]);
}

/// Rows of a fused `enumerate` loop recorded at the first hot iteration (hot count 1, so the
/// interpreter decides the fusion while the trace records): the loop variables advance
/// every iteration whichever way it decided (CPython 3.15 result).
#[test]
fn fused_rows_recorded_before_the_fusion_verdict_advance() {
    let mut interpreter = Interpreter::new(VmConfig {
        jit_hotloop: 1,
        ..config()
    })
    .unwrap_or_else(|error| panic!("start-up: {error}"));
    let vm = interpreter.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("builtins: {}", pending(vm)));
    assert!(jit::install(vm), "the configuration asks for an engine");
    let mut fixture = Fixture::load(interpreter);
    // sum(range(80)) + 80 distinct names.
    assert_eq!(fixture.call("named_rows", 80), int(3240));
}

/// `staticmethod`/`classmethod` loads (sites the interpreter keeps generic) and `__slots__`
/// fields record inline: no `CALLG` in the loops (CPython 3.15 results).
#[test]
fn wrapper_methods_and_slot_fields_record_without_fallback() {
    let mut fixture = Fixture::new();
    let traces = fixture.traces("shape_static", 300, int(89_700));
    assert_lowered("static", &traces, &["type.version"]);
    let traces = fixture.traces("shape_classmethod", 300, int(90_300));
    assert_lowered("classmethod", &traces, &["type.version"]);
    let traces = fixture.traces("slotted", 300, int(45_150));
    assert_lowered("slotted", &traces, &["ISTORE", "ILOAD", "hdr.aux"]);
}

/// Truth tests of instances whose class has neither `__bool__` nor `__len__` (constant true
/// behind the type's version, also in an inlined frame) and of `str` (its length field)
/// record inline: no trace steps a branch through `CALLG` (CPython 3.15 results).
#[test]
fn plain_instance_and_str_truth_tests_record_inline() {
    let mut fixture = Fixture::new();
    let traces = fixture.traces("plain_truth", 300, int(1200));
    assert_lowered("plain_truth", &traces, &["type.version"]);
    assert!(
        traces.iter().all(|text| !text.contains("CALLG")),
        "plain_truth: a CALLG in\n{}",
        traces.join("\n")
    );
    let traces = fixture.traces("str_truth", 300, int(1650));
    assert_lowered("str_truth", &traces, &["str.length"]);
    assert!(
        traces.iter().all(|text| !text.contains("CALLG")),
        "str_truth: a CALLG in\n{}",
        traces.join("\n")
    );
}

/// Compiled truth tests follow the class: a `__bool__` the class gains while the loop runs and
/// a `__class__` assignment to a class with `__len__` both leave through the type-version
/// guard (CPython 3.15 results; each loop runs twice, the second time on installed traces).
#[test]
fn compiled_truth_tests_follow_class_changes() {
    let mut fixture = Fixture::start(true);
    let cases: [(&str, i64, i64); 4] = [
        ("plain_truth", 300, 1200),
        ("str_truth", 300, 1650),
        ("truth_gains_bool", 300, 250),
        ("truth_changes_class", 300, 250),
    ];
    for _ in 0..2 {
        for (name, n, expected) in cases {
            assert_eq!(fixture.call(name, n), int(expected), "{name}({n})");
        }
    }
}

/// Asserts that one of `traces` holds every one of `needles` (whole words of the dump: one
/// helper's name may start with another's) and that none steps an instruction through
/// `CALLG` or calls a function opaquely (`call`, `call_python`, `call_python_args`): every
/// call was bound at recording and inlined.
fn assert_bound(name: &str, traces: &[String], needles: &[&str]) {
    let holds = |text: &str, needle: &str| text.split_whitespace().any(|word| word == needle);
    let opaque = ["CALLG", "call:call", "call:call_python", "call:call_python_args"];
    for text in traces {
        for marker in opaque {
            assert!(
                !holds(text, marker),
                "{name}: a trace holds {marker:?}:\n{text}"
            );
        }
    }
    let found = traces
        .iter()
        .any(|text| needles.iter().all(|needle| holds(text, needle)));
    assert!(
        found,
        "{name}: no trace holds {needles:?}:\n{}",
        traces.join("\n")
    );
}

/// Whether the dump `text` has a snapshot with an inlined frame (`F<slot>:K<function>`): a
/// call bound at recording, whether its `func.version` is guarded or a dependency.
fn has_inlined_frame(text: &str) -> bool {
    text.split([' ', '[']).any(|word| {
        word.strip_prefix('F')
            .and_then(|rest| rest.split_once(':'))
            .is_some_and(|(slot, function)| {
                !slot.is_empty()
                    && slot.bytes().all(|byte| byte.is_ascii_digit())
                    && function.starts_with('K')
            })
    })
}

/// Keyword calls, positional and keyword-only defaults, `*args`/`**kwargs` parameters, bound
/// methods called with keywords and `f(*args, **kwargs)` calls (packs built in the loop, a
/// forwarding wrapper) bind at recording: every call is an inlined frame behind a
/// `func.version` guard or a dependency on the function (`jit::deps`), with no `CALLG` and no
/// opaque call; a keyword-only default changed in place is read again. Results are
/// CPython's (3.15), recorded and compiled.
#[test]
fn keyword_and_star_calls_bind_at_recording() {
    let mut fixture = Fixture::new();
    let cases: [(&str, i64, &[&str]); 5] = [
        ("kw_only_calls", 21_100, &[]),
        // The private **kwargs pack can disappear, but its volatile observer check cannot.
        ("star_param_calls", 15_550, &["XLOAD", "#0x40"]),
        ("bound_kw_calls", 35_350, &["method.self"]),
        ("star_calls", 16_450, &["call:list_extend"]),
        ("dict_star_calls", 16_450, &["call:dict_merge_str", "call:dict_lookup"]),
    ];
    for (name, expected, needles) in cases {
        let traces = fixture.traces(name, 100, int(expected));
        assert_bound(name, &traces, needles);
        assert!(
            traces
                .iter()
                .any(|text| text.contains("func.version") || has_inlined_frame(text)),
            "{name}: no trace inlines the call:\n{}",
            traces.join("\n")
        );
    }
    assert_eq!(fixture.call("kwdefault_reads", 100), int(5793));
    let mut compiled = Fixture::start(true);
    let runs: [(&str, i64, i64); 7] = [
        ("kw_only_calls", 300, 183_300),
        ("star_param_calls", 300, 136_650),
        ("bound_kw_calls", 300, 316_050),
        ("star_calls", 300, 139_350),
        ("dict_star_calls", 300, 139_350),
        ("kwdefault_reads", 300, 47_393),
        ("kwdefault_reads", 100, 5793),
    ];
    for (name, n, expected) in runs {
        assert_eq!(compiled.call(name, n), int(expected), "{name}({n})");
    }
}

/// Positional literal, **literal forwarding, **kw binding, duplicate overwrite and
/// destructuring use their original SSA fields. Unique interned keys use compact storage;
/// duplicate keys retain ordered insertions. Both recipes can be sunk and restored.
#[test]
fn fixed_dict_fields_survive_inlined_calls_and_mapping_patterns() {
    use jit::ir::IrOp;
    let mut fixture = Fixture::new();
    assert_eq!(fixture.call("fixed_dict_paths", 100), int(15_750));
    let recordings = fixture.recorder().take_finished();
    let traces: Vec<_> = recordings.iter().map(check).collect();
    assert_bound("fixed_dict_paths", &traces, &["NEWCOMPACTDICT", "NEWDICT"]);
    assert!(recordings.iter().any(|trace| {
        let ir = &trace.ir;
        ir.inst_refs().any(|r| ir.op(r) == IrOp::LOOP)
            && ir.inst_refs().any(|r| ir.op(r) == IrOp::NEWCOMPACTDICT)
            && ir.inst_refs().any(|r| ir.op(r) == IrOp::NEWDICT)
            && ir.inst_refs().filter(|&r| matches!(ir.op(r), IrOp::NEWCOMPACTDICT | IrOp::NEWDICT))
                .all(|r| jit::ir::sunk::is_sunk(ir, r))
    }), "expected a loop with every dictionary allocation sunk:\n{}", traces.join("\n"));
    let materialised = [
        "DPROBE",
        "CALLG",
        "call:dict_get",
        "call:dict_set",
        "call:dict_lookup",
        "call:new_dict",
        "call:dict_merge_str",
    ];
    for marker in materialised {
        assert!(traces.iter().all(|trace| !trace.split_whitespace().any(|word| word == marker)),
            "fixed dictionary was materialised or probed ({marker}):\n{}", traces.join("\n"));
    }
    drop(fixture);
    let mut compiled = Fixture::start(true);
    assert_eq!(compiled.call("fixed_dict_paths", 300), int(137_250));
    compiled.interpreter.main_context_mut().rt.heap_mut().set_stress(gc::Stress::On);
    assert_eq!(compiled.call("fixed_dict_gc", 64), int(118));
}

#[test]
fn incremental_python_displays_use_guarded_shape_additions() {
    let mut fixture = Fixture::new();
    let traces = fixture.traces("incremental_python_shapes", 100, int(10000));
    assert_lowered(
        "Python shape transitions",
        &traces,
        &["NEWCOMPACTDICT", "call:dict_shape_add", "dict.inline_values"],
    );
    drop(fixture);
    let mut compiled = Fixture::start(true);
    assert_eq!(compiled.call("incremental_python_shapes", 300), int(90000));
    // One receiver site sees all three layouts (including an empty detached dictionary).
    assert_eq!(compiled.call("dict_layout_changes", 160), int(64 * 2 + 32 * 3 + 32 * 5));
}

/// An observer installed before or after compilation must see each Python dict, not
/// the recorder's private frozen templates.
#[test]
fn observed_literals_do_not_prepare_templates() {
    use abi::{GcHeader, ObjKind};
    use std::{cell::Cell, ptr::NonNull};

    thread_local! {
        static COUNTS: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
    }
    fn allocated(object: NonNull<GcHeader>, _: usize) {
        // SAFETY: the allocation observer runs immediately after header initialization.
        let kind = unsafe { object.as_ref() }.kind();
        COUNTS.with(|counts| {
            let (dicts, templates) = counts.get();
            counts.set((dicts + usize::from(kind == ObjKind::Dict),
                        templates + usize::from(kind == ObjKind::FrozenDict)));
        });
    }

    for warm in [false, true] {
        let mut fixture = Fixture::start(true);
        if warm {
            // Prepare the K template and the trace while unobserved. Installing
            // the observer must also invalidate the compiled allocation shortcut.
            assert_eq!(fixture.call("observed_literal", 100), int(4950));
        }
        let rt = &mut fixture.interpreter.main_context_mut().rt;
        COUNTS.set((0, 0));
        rt.heap_mut().set_alloc_observer(Some(gc::AllocObserver { allocated, freed: |_| {} }));
        let result = fixture.call("observed_literal", 100);
        fixture.interpreter.main_context_mut().rt.heap_mut().set_alloc_observer(None);
        let (dicts, templates) = COUNTS.get();
        assert_eq!(result, int(4950));
        assert!(dicts >= 100, "missing observable literal allocations (warm={warm}): {dicts}");
        assert_eq!(templates, 0, "private template allocation leaked to observer");
    }
}

/// A global read in a loop whose body deletes and re-adds that global around another key
/// (the globals' keys version drops to 0 and the entry moves every iteration) is re-read
/// each time, recorded and compiled (CPython 3.15 results).
#[test]
fn globals_whose_keys_change_are_read_again() {
    let mut fixture = Fixture::new();
    assert_eq!(fixture.call("global_churn", 100), int(4856));
    let mut compiled = Fixture::start(true);
    for (n, expected) in [(100, 4856), (300, 44_556), (100, 4856)] {
        assert_eq!(
            compiled.call("global_churn", n),
            int(expected),
            "global_churn({n})"
        );
    }
}

/// `map(f, xs)` and `filter(f, xs)` loops, whose Python function the interpreter calls as a
/// frame of the loop (`CONT_MAP`/`CONT_FILTER`), record the source's step inline and the
/// function's body as an inlined frame, without `CALLG` (CPython 3.15 results), and run
/// compiled.
#[test]
fn map_and_filter_steps_inline_their_function() {
    let mut fixture = Fixture::new();
    let traces = fixture.traces("mapped", 100, int(14_850));
    assert_lowered("map", &traces, &["rangeit."]);
    let traces = fixture.traces("filtered", 100, int(2500));
    assert_lowered("filter", &traces, &["seqit.index"]);
    let mut compiled = Fixture::start(true);
    assert_eq!(compiled.call("mapped", 300), int(134_550), "mapped(300)");
    assert_eq!(compiled.call("filtered", 300), int(22_500), "filtered(300)");
}

/// Instances with a Python `__call__`, keyword calls bound at recording,
/// `super().__init__(...)` chains and Python `__getitem__`/`__setitem__` record inline
/// (CPython 3.15 results), and run compiled.
#[test]
fn callable_instances_keyword_calls_and_super_inits_record_inline() {
    let mut fixture = Fixture::new();
    let traces = fixture.traces("callable_instances", 100, int(5250));
    assert_lowered("callable", &traces, &["KOBJ"]);
    let traces = fixture.traces("keyword_calls", 100, int(15_250));
    assert_lowered("keywords", &traces, &["KOBJ"]);
    let traces = fixture.traces("super_inits", 100, int(5150));
    assert_lowered("super", &traces, &["NEWOBJ"]);
    let traces = fixture.traces("grid_items", 100, int(4465));
    assert_lowered("dunders", &traces, &["list.items"]);
    let mut compiled = Fixture::start(true);
    let cases: [(&str, i64, i64); 4] = [
        ("callable_instances", 300, 45_750),
        ("keyword_calls", 300, 135_750),
        ("super_inits", 300, 45_450),
        ("grid_items", 300, 43_365),
    ];
    for (name, n, expected) in cases {
        assert_eq!(compiled.call(name, n), int(expected), "{name}({n})");
    }
}

/// Generator-expression consumers `min`/`max` (a `MIN`/`MAX` chain) and `sorted`
/// (`consumer_build`), one in an inlined function's frame (no generator made), a raise
/// through an inlined frame caught by `except E as name:` that reads only `name.args` (the
/// exception constructed, no `raise_through`), and a loop over `reversed(list)` (its index
/// counting down) record without `CALLG`; compiled results as CPython 3.15's.
#[test]
fn consumers_bound_raises_and_reversed_loops_record_inline() {
    let mut fixture = Fixture::new();
    let traces = fixture.traces("reducers", 100, int(5950));
    assert_lowered("reducers", &traces, &["MIN", "MAX", "call:consumer_build"]);
    let traces = fixture.traces("bound_args", 100, int(295));
    assert!(
        traces.iter().any(|text| text.contains("call:new_direct")
            && !text.contains("call:raise_through")
            && !text.contains("CALLG")),
        "bound args: the raise kept its construction only:\n{}",
        traces.join("\n")
    );
    let traces = fixture.traces("backwards", 100, int(49_500));
    // (`index - 1` folds to `index + -1`.)
    assert_lowered("reversed", &traces, &["seqit.index", "KI64 -1"]);
    let traces = fixture.traces("nested_all", 100, int(100));
    assert!(
        traces
            .iter()
            .any(|text| !text.contains("call:gen_new") && !text.contains("CALLG")),
        "nested consumer: no generator made:\n{}",
        traces.join("\n")
    );
    let mut compiled = Fixture::start(true);
    let cases: [(&str, i64, i64); 4] = [
        ("reducers", 300, 47_850),
        ("bound_args", 300, 897),
        ("backwards", 300, 448_500),
        ("nested_all", 300, 300),
    ];
    for (name, n, expected) in cases {
        assert_eq!(compiled.call(name, n), int(expected), "{name}({n})");
    }
}
