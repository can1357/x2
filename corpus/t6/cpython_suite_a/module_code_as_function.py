# tier: 6
# features: compile, function, top_level_await
# expect: stdout
# Module code called through FunctionType uses its globals as locals, as
# CPython's _PyFunction_Vectorcall does (test_builtin.test_compile_top_level_await).
import ast
from types import FunctionType


async def arange(n):
    for i in range(n):
        yield i


def drive(coro):
    try:
        coro.send(None)
    except StopIteration as stop:
        return stop.value


for mode in ("exec", "single"):
    g = {"a": 0, "arange": arange}
    co = compile("async for i in arange(3):\n    a += i\n", "?", mode,
                 flags=ast.PyCF_ALLOW_TOP_LEVEL_AWAIT)
    drive(FunctionType(co, g)())
    print(mode, g["a"])
    g = {"b": 2}
    FunctionType(compile("c = b * 21\n", "?", mode), g)()
    print(mode, g["c"])

g = {"x": 1}
FunctionType(compile("del x\ny = locals() is globals()", "?", "exec"), g)()
print(sorted(k for k in g if k != "__builtins__"), g["y"])
