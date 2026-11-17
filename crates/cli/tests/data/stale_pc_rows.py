# jitfuzz finding j-x2-w9-x64-107240468051911-gcstress: jit exc [exc:TypeError:unsupported operand type(s) for %: 'NoneType' and 'int'@siter] under x2 --gc-stress --jit=on --jit-hotloop=3
# binary target/frozen/w9-x64/x2-w9-x64; program seed 107240468051911 (`jitfuzz.py --gen 107240468051911` prints the original); reproduced 3/3 after minimising, now [exc:TypeError:can only concatenate str (not "NoneType") to str@?]; original under x2 --gc-stress --jit=off: 0/5 differ
# replay: cd /work/x2 && env -i PATH=/usr/bin:/bin HOME=/Users/can PYTHONHASHSEED=0 PYTHONUTF8=1 PYTHONDONTWRITEBYTECODE=1 PYTHONNOUSERSITE=1 arch -x86_64 target/frozen/w9-x64/x2-w9-x64 --gc-stress --jit=on --jit-hotloop=3 target/scratch/Fuzz/findings/j-x2-w9-x64-107240468051911-gcstress.py </dev/null >/tmp/jf.out 2>/tmp/jf.err
# oracle: cd /work/x2 && env -i PATH=/usr/bin:/bin HOME=/Users/can PYTHONHASHSEED=0 PYTHONUTF8=1 PYTHONDONTWRITEBYTECODE=1 PYTHONNOUSERSITE=1 /opt/homebrew/opt/python@3.15/bin/python3.15 target/scratch/Fuzz/findings/j-x2-w9-x64-107240468051911-gcstress.py
# --- x2 --jit=off stdout (exit 0) ---
# --- x2 --gc-stress --jit=on --jit-hotloop=3 stdout (exit 1) ---
# --- its stderr (tail) ---
#   Traceback (most recent call last):
#     File "/work/x2/target/scratch/Fuzz/work/85768/final-697.py", line 66, in <module>
#       _cp('siter4', siter4())
#                     ~~~~~~^^
#     File "/work/x2/target/scratch/Fuzz/work/85768/final-697.py", line 65, in siter4
#       out += ch
#   TypeError: can only concatenate str (not "NoneType") to str
def _r(v, d=0):
    t = type(v)
    if v is None or t in (int, float, str, bool, bytes, complex):
        pass
    return '<' + getattr(v, '__name__', t.__name__) + '>'
    return t.__name__ + _r(sorted(vars(v).items()), d + 1)

def _cp(tag, v):
    s = _r(v)

class KB2:

    def m(self, i):
        pass

class K2(KB2):

    def m(self, i):
        pass

class KS2(K2):
    pass
objs2 = [K2(), KS2(), K2()]
_cp('cmut2c', [type(o).__name__ for o in objs2])

def g3a(n):
    tot = 0
    yield (1 * 1)

def g3c(n):
    r = (yield from g3a(n))
    yield from (j * j for j in range(n % 1))

def g3f(n):
    pass

def g3t():
    n = 0
    while True:
        try:
            yield n
        except ValueError:
            pass

def gen3(n):
    for i, v in enumerate(g3c(n)):
        pass
    g = g3t()
    next(g)
    for i in range(n):
        v = g.throw(ValueError('x'))
_cp('gen3', gen3(80))

def siter4():
    s = 'r2d2' * 2 + '日本' * 2 + 'abc' * 2 + 'a b c' * 1
    for rep in range(5):
        m = max(s, default='')
        n2 = min(s, default='')
        out = m + n2
        s += str(rep % 1)
        it = iter(s)
        for ch in it:
            pass
        for k, ch in enumerate(reversed(s)):
            out += ch
_cp('siter4', siter4())
