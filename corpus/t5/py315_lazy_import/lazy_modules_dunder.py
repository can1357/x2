# tier: 5
# features: py315, lazy_import, import
# expect: stdout
# A module-level __lazy_modules__ list makes the named imports lazy.
import os, sys, tempfile
tmp = tempfile.TemporaryDirectory()
sys.path.insert(0, tmp.name)
def write(rel, text):
    path = os.path.join(tmp.name, *rel.split("/"))
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as handle:
        handle.write(text)
write("lm_dep.py", "print('load lm_dep')\nV = 'dep'\n")
write("lm_other.py", "print('load lm_other')\nW = 'other'\n")
write("lm_user.py", "__lazy_modules__ = ['lm_dep']\nimport lm_dep\nimport lm_other\nfrom lm_dep import V\nprint('lm_user body', type(globals()['lm_dep']).__name__, type(globals()['lm_other']).__name__, type(globals()['V']).__name__)\ndef get():\n    return lm_dep.V + '/' + V\n")
import lm_user
print("lm_dep loaded?", "lm_dep" in sys.modules)
print(lm_user.get())
print("lm_dep loaded?", "lm_dep" in sys.modules)
