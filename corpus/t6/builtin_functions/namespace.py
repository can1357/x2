# tier: 6
# features: builtin_functions, builtins, namespace, exec, print, compile, sorted, eval, type
# expect: stdout
g = {"__builtins__": {}}
l = {}
exec("x = 3\ny = x + 4", g, l)
print(sorted(l.items()), eval("x * y", g, l))
c = compile("a + 2", "<test>", "eval")
print(eval(c, {"__builtins__": {}, "a": 8}))
try:
    compile("if", "<test>", "exec")
except SyntaxError as e:
    print(type(e).__name__)
