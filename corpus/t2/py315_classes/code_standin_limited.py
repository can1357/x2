# tier: 2
# features: py315, code, type, traceback
# expect: stdout
import types
C = types.CodeType
# Cython's limited-API forms: zeroed bytecode sized to its line table, and traceback frames
# from `compile("_getframe()", ...)` moved with `replace(co_firstlineno=...)`.
import sys
z = C(1, 0, 0, 1, 0, 3, bytes(8), (), (), ("a",), "z.pyx", "zf", "zf", 9, b"\x80\x00", b"")
print(z.co_code, z.co_firstlineno, z.co_linetable)
def g():
    return 1
before = {line for *_, line in g.__code__.co_lines() if line}
after = {line for *_, line in g.__code__.replace(co_firstlineno=g.__code__.co_firstlineno + 100).co_lines() if line}
print(min(after) - min(before), max(after) - max(before))
frame_code = compile("_getframe()", "x.pyx", "eval").replace(co_firstlineno=55, co_name="fn")
frame = eval(frame_code, {"_getframe": sys._getframe})
print(frame.f_lineno, frame.f_code.co_name, frame.f_code.co_filename)
