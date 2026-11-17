# tier: 5
# features: py315, lazy_import, import, scoping
# expect: stdout
# Which operations reify a lazy binding and which leave the proxy alone.
import os, sys, tempfile
tmp = tempfile.TemporaryDirectory()
sys.path.insert(0, tmp.name)
def write(rel, text):
    path = os.path.join(tmp.name, *rel.split("/"))
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as handle:
        handle.write(text)
for name in "abcdef":
    write(f"rp_{name}.py", f"print('load rp_{name}')\nNAME = '{name}'\n")
lazy import rp_a, rp_b, rp_c, rp_d, rp_e, rp_f
g = globals()
print("1 subscript", type(g["rp_a"]).__name__)
print("2 get", type(g.get("rp_b")).__name__)
print("3 in", "rp_c" in g, "rp_c" in dir())
def use_in_function():
    return rp_a.NAME
print("4 function", use_in_function(), type(g["rp_a"]).__name__)
print("5 name", rp_b.NAME, type(g["rp_b"]).__name__)
def local_copy():
    proxy = g["rp_c"]
    return type(proxy).__name__, type(proxy.resolve()).__name__
print("6 resolve", local_copy(), type(g["rp_c"]).__name__)
rp_c
print("7 bare name", type(g["rp_c"]).__name__)
del rp_d
print("8 deleted", "rp_d" in g, "rp_d" in sys.modules)
rp_e = "rebound"
print("9 rebound", rp_e, "rp_e" in sys.modules)
print("10 never used", "rp_f" in sys.modules, type(g["rp_f"]).__name__)
