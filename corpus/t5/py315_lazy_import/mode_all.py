# tier: 5
# features: py315, lazy_import, import, sys
# expect: stdout
# sys.set_lazy_imports('all') makes ordinary top-level imports lazy.
import os, sys, tempfile
tmp = tempfile.TemporaryDirectory()
sys.path.insert(0, tmp.name)
def write(rel, text):
    path = os.path.join(tmp.name, *rel.split("/"))
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as handle:
        handle.write(text)
for name in ("la_one", "la_two", "la_three"):
    write(f"{name}.py", f"print('load {name}')\nNAME = '{name}'\n")
write("la_user.py", "import la_two\nfrom la_three import NAME as THREE\ndef f():\n    import la_one\n    return la_one.NAME\nprint('la_user body', type(globals()['la_two']).__name__)\n")
print(sys.get_lazy_imports())
for mode in ("none", "ALL", "", "lazy", 1):
    try:
        sys.set_lazy_imports(mode)
    except (ValueError, TypeError) as exc:
        print(repr(mode), type(exc).__name__, exc)
sys.set_lazy_imports("all")
print(sys.get_lazy_imports())
import la_one
print("la_one proxy", type(globals()["la_one"]).__name__, "la_one" in sys.modules)
import la_user
print(la_user.la_two.NAME, la_user.THREE, la_user.f())
sys.set_lazy_imports("normal")
print(sys.get_lazy_imports())
import la_one as again
print("normal import", type(globals()["again"]).__name__, la_one.NAME)
