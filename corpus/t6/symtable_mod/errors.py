# tier: 6
# features: symtable
# expect: stdout
import _symtable

def attempt(*args, **kwargs):
    try:
        top = _symtable.symtable(*args, **kwargs)
        print("ok", top.type, top.name, sorted(top.symbols))
    except (SyntaxError, TypeError, ValueError, UnicodeError) as e:
        print(type(e).__name__, e.args[0] if e.args else None)
        if isinstance(e, SyntaxError):
            print("  ", len(e.args), e.lineno, e.offset, e.end_lineno, e.end_offset, e.text)

attempt("x = 1", "f.py", "exec", module="pkg.mod")
attempt(b"y = 2", b"f.py", "exec")
attempt(bytearray(b"z = 3"), "f.py", "exec")
attempt(b"# coding: latin-1\nw = '\xe9'", "f.py", "exec")
attempt("x =", "f.py", "exec")
attempt("x", "f.py", "bad")
attempt("x", "f.py", b"exec")
attempt(1, "f.py", "exec")
attempt("x", 1, "exec")
attempt("x", "f.py", "exec", module=1)
attempt("x")
attempt("x", "f.py", "exec", "m")
attempt("x\0", "f.py", "exec")
attempt("\udc80", "f.py", "exec")
attempt("def f():\n  nonlocal q", "f.py", "exec")
attempt("def f(a, b, a): pass", "f.py", "exec")
attempt("await x", "f.py", "exec")
attempt("def f():\n    é = 1; nonlocal y", "f.py", "exec")
attempt("def f():\n  x = 1\n  global x", "f.py", "exec")
attempt("def f():\n  from m import *", "f.py", "exec")
attempt("from __future__ import braces", "f.py", "exec")
attempt("x = 1\nfrom __future__ import annotations", "f.py", "exec")
attempt("class C:\n  [(z := 1) for q in y]", "f.py", "exec")
attempt("return 1", "f.py", "exec")
attempt("yield 1", "f.py", "exec")
attempt("nonlocal x", "f.py", "exec")
