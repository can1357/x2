# The `_x2.sig_*` natives (ADR 0184): one per argument and result kind of a typed entry,
# called from hot loops on boundary values. Every tier prints the same; the typed entry and
# the boxed body agree, and values the typed entry does not take reach the boxed body.
import _x2

ints = [0, 1, -1, 127, 128, -128, -129, 255, 256, 32767, -32768, 65535, 65536,
        2**31 - 1, -2**31, 2**31, 2**32 - 1, 2**32, 2**46 - 1, -2**46, 2**53, 2**63 - 1,
        -2**63, 2**63, 2**64 - 1]
floats = [0.0, -0.0, 0.5, -1.5, 1.0, -128.0, 2147483648.0, 4294967295.0, 2.0**46,
          2.0**53, -2.0**62, 2.0**63, float("nan"), float("inf"), float("-inf"), 0.1,
          16777217.0, 3.4028235677973366e38, 1e39, 1.401298464324817e-45]
values = ints + floats + [True, False, None, "7"]


def text(x):
    if isinstance(x, float) and x == 0.0:
        return "-0.0" if str(x)[0] == "-" else "0.0"
    return repr(x)


def sweep(name, f):
    # The values `f` takes are found first (that loop raises, so it stays interpreted); the
    # hot loop then calls it on those alone, so it is compiled.
    ok = []
    thrown = []
    for k, v in enumerate(values):
        try:
            f(v)
            ok.append(v)
        except (TypeError, ValueError, OverflowError) as e:
            thrown.append(f"{k}:{type(e).__name__}")
    out = []
    for round in range(40):
        for v in ok:
            r = text(f(v))
            if round == 39:
                out.append(r)
    print(name, " ".join(out), "| raises", " ".join(thrown))


for name in ["sig_i8", "sig_i16", "sig_i32", "sig_u8", "sig_u16", "sig_u32", "sig_scale",
             "sig_bool", "sig_unot", "sig_ptr", "sig_not", "sig_f32", "sig_f32_in",
             "sig_checked"]:
    sweep(name, getattr(_x2, name))


def kinds(n):
    # One loop calling natives of several kinds on values every typed entry takes.
    t = 0.0
    flags = 0
    for i in range(n):
        t += _x2.sig_i8(i * 37) + _x2.sig_u32(-i) + _x2.sig_f32(i * 0.1)
        t += _x2.sig_f32_in(i + 0.5) + _x2.sig_ptr(i) + _x2.sig_unot(i) + _x2.sig_scale(i - 500)
        if _x2.sig_not(i < 700):
            flags += 1
    return t, flags


print("kinds", kinds(1000))


def mix(n):
    t = 0.0
    for i in range(n):
        t += _x2.sig_mix(i % 256 - 128, i % 256, -i, i, i * 1000 - 2**31, 2**32 - 1 - i,
                          i * 0.1, i / 3)
    return t


print("mix", text(mix(5000)))


def counter(n):
    base = _x2.sig_count()
    t = 0
    for i in range(n):
        _x2.sig_bump(i)
        t += _x2.sig_count() - base
    return t


print("counter", counter(5000), counter(3))


def raising(n, bad):
    t = 0
    i = 0
    try:
        while i < n:
            t += _x2.sig_checked(i if i != bad else -1)
            i += 1
    except ValueError as e:
        return (t, i, str(e))
    return (t, i)


print("raising", raising(5000, 4000), raising(100, -1))

assert _x2.sig_i32(2**31) == -2**31
assert _x2.sig_u32(-1) == 2**32 - 1
assert _x2.sig_f32(0.1) == 0.10000000149011612
assert _x2.sig_f32_in(16777217.0) == 16777216.0
assert _x2.sig_unot(0) == float(2**64 - 1)
assert _x2.sig_ptr(1) == float(2**47 + 1)
assert _x2.sig_scale(1) == 2**20
assert _x2.sig_not(False) is True
assert _x2.sig_bump(1) is None
print("asserts ok")
