# RUN: --jit=off --baseline=off --gc-verify %s
# STDOUT: ../../ok.out

from ints import n, add, div
from operator import index
class I(int): pass
for bits in (5, 80, 255, 4500):
    x = n(bits)
    y = (1 << bits) + 1
    assert not isinstance(x, int)
    assert type(int(x)) is int and index(x) == y == int(x)
    assert int(add(x)) == y + 1
    if bits < 1024:
        assert float(x) == float(y) and complex(x) == complex(y)
        for method, recv in ((float.__add__, 0.0), (complex.__add__, 0j), (int.__add__, 0)):
            assert method(recv, I(y)) == method(recv, y)
            assert method(recv, x) is NotImplemented
    try:
        add(y)
    except Exception as e:
        assert "Invalid mix of BigInt" in str(e), str(e)
    else:
        raise AssertionError("JS BigInt addition accepted Python int")
    q, r = div(n(bits + 1), x)
    assert int(q) == 1 and int(r) == (1 << bits)
print("ok")
