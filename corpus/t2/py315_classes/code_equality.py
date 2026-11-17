# tier: 2
# features: code
# expect: stdout
# Code objects compare and hash by fields (CPython's code_richcompare/code_hash): name,
# counts, flags, first line, names, constants by constant key and positions; not the file
# name, qualified name or stack size.
def c(src, fn="a.py", mode="exec"):
    return compile(src, fn, mode)
cases = [
    ("same src", c("x=1"), c("x=1")),
    ("filename differs", c("x=1", "a.py"), c("x=1", "b.py")),
    ("mode", c("1", mode="eval"), c("1", mode="exec")),
    ("consts 1 vs 1.0", c("x=1"), c("x=1.0")),
    ("consts 0.0 vs -0.0", c("x=0.0"), c("x=-0.0")),
    ("names", c("x=1"), c("y=1")),
    ("line", c("x=1"), c("\nx=1")),
    ("col", c("x=1"), c("x =1")),
    ("nested fn", c("def f(): return 1"), c("def f(): return 1")),
    ("nested fn name", c("def f(): return 1"), c("def g(): return 1")),
]
co = c("def f(a): return a")
f = co.co_consts[0]
cases += [
    ("replace name", f, f.replace(co_name="g")),
    ("replace qualname", f, f.replace(co_qualname="g")),
    ("replace filename", f, f.replace(co_filename="z")),
    ("replace firstlineno", f, f.replace(co_firstlineno=9)),
    ("replace varnames", f, f.replace(co_varnames=("b",))),
    ("replace consts", f, f.replace(co_consts=f.co_consts)),
    ("replace flags", f, f.replace(co_flags=f.co_flags | 0x100000)),
    ("replace stacksize", f, f.replace(co_stacksize=f.co_stacksize + 5)),
]
def g1(): return 1
def g2(): return 1
cases.append(("two defs", g1.__code__, g2.__code__))
lam = [lambda: 0 for _ in range(2)]
print(len({c('x=1'), c('x=1'), c('x=2')}))
cases.append(("loop lambdas", lam[0].__code__, lam[1].__code__))
for label, a, b in cases:
    print(label, a == b, a != b, (hash(a) == hash(b)) if a == b else "-")
print(c("x=1") == 5, c("x=1").__eq__(5))
