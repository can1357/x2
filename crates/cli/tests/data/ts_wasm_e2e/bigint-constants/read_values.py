# RUN: --jit=off --baseline=off %s
# STDOUT: ../../ok.out

from values import word, wide
import marshal, types
for fn, expected in ((word, 9007199254740993), (wide, 2**136 + 1)):
    for code in (fn.__code__, marshal.loads(marshal.dumps(fn.__code__))):
        rebuilt = types.FunctionType(code, fn.__globals__)
        value = rebuilt()
        assert type(value).__name__ == "BigInt" and int(value) == expected
        assert any(constant is value for constant in code.co_consts)
print("ok")
