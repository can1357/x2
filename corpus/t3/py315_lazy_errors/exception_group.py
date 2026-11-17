# tier: 3
# features: py315, lazy_import, exception_groups
# expect: stdout
# Lazy import failures collected into an ExceptionGroup and split with except*.
import os, sys, tempfile
tmp = tempfile.TemporaryDirectory()
sys.path.insert(0, tmp.name)
def write(name, text):
    with open(os.path.join(tmp.name, name), "w") as handle:
        handle.write(text)
write("eg_cycle.py", "import __main__\nX = __main__.eg_cycle\n")
write("eg_value.py", "raise ValueError('eg_value body')\n")
lazy import eg_missing_mod
lazy import eg_cycle
lazy import eg_value
errors = []
for name in ("eg_missing_mod", "eg_cycle", "eg_value"):
    try:
        eval(name)
    except Exception as exc:
        errors.append(exc)
print([type(e).__name__ for e in errors])
group = ExceptionGroup("lazy failures", errors)
try:
    raise group
except* ImportCycleError as eg:
    print("cycle", [str(e) for e in eg.exceptions])
except* ModuleNotFoundError as eg:
    print("missing", [e.name for e in eg.exceptions])
except* ImportError as eg:
    print("other import", eg.exceptions)
except* ValueError as eg:
    print("value", [str(e) for e in eg.exceptions], [str(e.__cause__) for e in eg.exceptions])
match_import, rest = group.split(ImportError)
print(len(match_import.exceptions), [type(e).__name__ for e in rest.exceptions])
print(issubclass(ImportCycleError, ModuleNotFoundError), issubclass(ModuleNotFoundError, ImportError))
