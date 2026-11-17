# tier: 6
# features: symtable, syntax-errors
# expect: stdout
import _symtable

cases = [
    'def f():\n  nonlocal x', 'def f():\n  x=1\n  def g():\n    global x\n    nonlocal x',
    'def f(x):\n  global x', 'def f(x):\n  nonlocal x', 'def f():\n  x=1\n  global x',
    'def f():\n  x=1\n  def g():\n    x=1\n    nonlocal x', 'def f():\n  print(x)\n  global x',
    'def f():\n  x=1\n  def g():\n    print(x)\n    nonlocal x', 'def f():\n  x: int\n  global x',
    'def f():\n  x=1\n  def g():\n    x: int\n    nonlocal x',
    'def f():\n  global x\n  x: int = 1',
    'def f():\n  x=1\n  def g():\n    nonlocal x\n    x: int = 1', 'x: int\nglobal x',
    'def f(x: (yield)): pass', 'def f(x: (await y)): pass', 'def f(x: (y := 1)): pass',
    'x: (yield) = 1', 'type A = (yield)', 'type A = (await x)', 'type A = (y := 1)',
    'def f[T: (yield)](): pass', 'def f[T: ((yield), int)](): pass', 'def f[T = (yield)](): pass',
    'def f[*T = (yield)](): pass', 'def f[**P = (yield)](): pass', 'class C[T](x := 1): pass',
    'def f[T](x=(yield)): pass', 'class C[T]((yield)): pass', '[i for i in range(3) if (i := 1)]',
    '[(j := 1) for i in range(3) for j in range(2)]',
    'def f():\n  [i for i in range(3) for j in range((k := 1))]',
    'class C:\n  [(z := 1) for q in y]', 'type A = [(z := 1) for q in y]',
    'def f[T: [(z := 1) for q in y]](): pass', 'class C[T]([(z := 1) for q in y]): pass',
    'def f():\n  global x\n  [x for x in y]', 'def f():\n  [(x := 0) for x in y]',
    'def f[T]():\n  nonlocal T', '[(yield) for x in y]', '{(yield) for x in y}',
    '{(yield): 1 for x in y}', '((yield) for x in y)', 'def f():\n  async for x in y: pass',
    'def f():\n  async with x: pass', 'def f():\n  [x async for x in y]', '__debug__ = 1',
    'def f(__debug__): pass', 'del __debug__', 'for __debug__ in x: pass', 'import __debug__',
    'class C:\n  def f(self):\n    nonlocal __class__', 'def f[__classdict__](): pass',
    'def f[T, T](): pass', 'from __future__ import nope', 'def f():\n  lazy import x',
]
for src in cases:
    for check in (lambda: compile(src, "f", "exec"), lambda: _symtable.symtable(src, "f", "exec")):
        try:
            check()
            print("ok")
        except SyntaxError as e:
            print(f"{e.msg!r} {e.lineno} {e.offset} {e.end_lineno} {e.end_offset}")
