# tier: 7
# features: program, jit, globals, builtins, invalidation
# expect: stdout
# Traces that read module globals, builtins and module attributes through their dict's key
# layout, and inline calls with default arguments, while those change in the middle of a
# hot loop: a global rebound or deleted, a builtin shadowed by a new global, a builtin
# replaced in the builtins module, a module attribute added, a function's __defaults__ and
# __code__ replaced. Every result must be the one the interpreter computes.
import builtins
import types

K = 3

def helper(x):
    return x + 1

def rebinding(n):
    global K
    total = 0
    for i in range(n):
        total += K + helper(i)
        if i == n // 2:
            K = 5
    K = 3
    return total

def shadow_builtin(n):
    total = 0
    for i in range(n):
        total += len("abc")
        if i == 1000:
            globals()["len"] = lambda s: 10
    del globals()["len"]
    return total

real_abs = builtins.abs

def replace_builtin(n):
    total = 0
    for i in range(n):
        total += abs(-2)
        if i == 600:
            builtins.abs = lambda x: 100
    builtins.abs = real_abs
    return total

def new_global_keys(n):
    total = 0
    for i in range(n):
        total += K
        if i % 500 == 0:
            globals()["extra_%d" % i] = i
    return total

mod = types.ModuleType("mod")
mod.value = 2

def module_attribute(n):
    total = 0
    for i in range(n):
        total += mod.value
        if i == 700:
            mod.other = 1
        if i == 1400:
            mod.value = 9
    return total

def with_default(x, step=1):
    return x + step

def defaults_change(n):
    total = 0
    for i in range(n):
        total = with_default(total)
        if i == 800:
            with_default.__defaults__ = (4,)
    with_default.__defaults__ = (1,)
    return total

def plus_two(x, step=1):
    return x + 2

def code_change(n):
    total = 0
    for i in range(n):
        total = with_default(total)
        if i == 1200:
            with_default.__code__ = plus_two.__code__
    return total

for f in (rebinding, shadow_builtin, replace_builtin, new_global_keys, module_attribute,
          defaults_change, code_change):
    print(f.__name__, f(2000), f(3000))
