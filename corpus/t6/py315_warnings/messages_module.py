# tier: 6
# features: py315, warnings
# expect: stdout
# warnings messages and filters in 3.15.
import warnings
for category in (int, "UserWarning", None.__class__):
    try:
        warnings.warn("x", category)
    except TypeError as exc:
        print("TypeError", exc)
with warnings.catch_warnings(record=True) as caught:
    warnings.simplefilter("always")
    warnings.warn("first", UserWarning)
    warnings.warn_explicit("explicit", RuntimeWarning, "file.py", 7, module="pkg.mod")
for w in caught:
    print(w.category.__name__, w.message, w.lineno, getattr(w, "module", "-"))
print(str(caught[1]).replace(repr(caught[1].filename), "FILE"))
m = warnings.WarningMessage("msg", UserWarning, "f.py", 3, module="m")
print(m, m.module)
print(warnings.WarningMessage._WARNING_DETAILS)
