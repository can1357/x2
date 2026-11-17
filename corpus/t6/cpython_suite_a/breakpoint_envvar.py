# tier: 6
# features: sys, breakpoint, warnings
# expect: stdout
# Unimportable $PYTHONBREAKPOINT values warn with the quoted value
# (test_builtin.TestBreakpoint.test_envar_unimportable).
import os
import sys
import warnings

sys.breakpointhook = sys.__breakpointhook__
for value in (".", "..", ".foo", "foo.", ".int", "int.", ".foo.bar",
              "..foo.bar", "/./", "nosuchbuiltin", "nosuchmodule.nosuchcallable"):
    os.environ["PYTHONBREAKPOINT"] = value
    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter("always")
        breakpoint()
    print([(w.category.__name__, str(w.message)) for w in caught])
os.environ["PYTHONBREAKPOINT"] = "0"
print(breakpoint())
os.environ["PYTHONBREAKPOINT"] = "builtins.len"
try:
    breakpoint()
except TypeError as error:
    print("TypeError", error)
