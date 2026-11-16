# tier: 6
# features: builtin_functions, builtins, globals_locals, print, locals, globals, sorted
# expect: stdout
marker = 7
print(globals()["marker"], "missing" in globals())
def f(a):
    b = a + 1
    snap = locals()
    snap["a"] = 99
    print(a, b, sorted(snap))
    print(locals()["a"])
f(3)
