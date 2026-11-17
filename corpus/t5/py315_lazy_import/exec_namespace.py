# tier: 5
# features: py315, lazy_import, exec
# expect: stdout
# exec() with one namespace counts as module level; separate locals do not.
import os, sys, tempfile
tmp = tempfile.TemporaryDirectory()
sys.path.insert(0, tmp.name)
def write(rel, text):
    path = os.path.join(tmp.name, *rel.split("/"))
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as handle:
        handle.write(text)
write("ex_mod.py", "print('load ex_mod')\nV = 'ex'\n")
ns = {"__name__": "exec_ns"}
exec("lazy import ex_mod\nproxy_type = type(globals()['ex_mod']).__name__", ns)
print(ns["proxy_type"], "ex_mod" in sys.modules)
exec("value = ex_mod.V", ns)
print(ns["value"], type(ns["ex_mod"]).__name__)
try:
    exec("lazy import ex_mod", {}, {})
except SyntaxError as exc:
    print("SyntaxError", exc.msg)
code = compile("lazy from ex_mod import V as W", "<c>", "exec")
ns2 = {"__name__": "ns2"}
exec(code, ns2)
print(type(ns2["W"]).__name__)
exec("print('W is', W)", ns2)
print(type(ns2["W"]).__name__)
try:
    eval("lazy")
except NameError as exc:
    print("NameError", exc)
