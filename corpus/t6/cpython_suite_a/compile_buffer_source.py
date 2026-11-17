# tier: 6
# features: compile, eval, exec, buffer
# expect: stdout
# compile(), eval() and exec() take any PyBUF_SIMPLE buffer as source
# (test_compile.test_null_terminated).
import array

print(eval(memoryview(b"1+1")), eval(bytearray(b"2")), eval(array.array("b", b"3")))
print(eval(compile(memoryview(b"$23$")[1:-1], "<dummy>", "eval")))
print(eval(compile(memoryview(b"123\x00")[1:-1], "<dummy>", "eval")))
namespace = {}
exec(memoryview(b"x = 41 + 1"), namespace)
print(namespace["x"])
for source in [memoryview(b"123\x00"), memoryview(b"12345")[::2], 42, None]:
    for function in (lambda s: compile(s, "<dummy>", "eval"), eval, exec):
        try:
            function(source)
        except (SyntaxError, TypeError) as error:
            print(type(error).__name__, error)
