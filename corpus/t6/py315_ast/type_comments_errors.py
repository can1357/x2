# tier: 6
# features: py315, ast, type_comments
# expect: stdout
# ast.parse(type_comments=True) rejects misplaced type comments like CPython.
import ast

INVALID = [
    "x: int = 1  # type: int\n",
    "x += 1  # type: int\n",
    "f()  # type: int\n",
    "# type: int\nx = 1\n",
    "if x:  # type: int\n  pass\n",
    "while x:  # type: int\n  pass\n",
    "class C:  # type: int\n  pass\n",
    "x = (1,  # type: int\n  2)\n",
    "def f(): pass  # type: () -> None\n",
    "lambda a, # type: int\n: 1\n",
    "def f(a, /, # type: int\n b): pass\n",
    "def f(a # type: int\n, b): pass\n",
    "def f(*a # type: int\n , b): pass\n",
    "def f(a=1, # type: int\n *, b # type: str\n , **k): pass\n",
    "def f(a, *, # type: int\n b): pass\n",
    "try:  # type: ignore\n  pass\nexcept:  # type: int\n  pass\n",
    "for x in y:  # type: int\n  pass\nelse:  # type: int\n  pass\n",
    "def f():\n  x=1\n  # type: int\n  y=2\n",
    "def f():\n  # type: int\n  # type: str\n  pass\n",
    "with a:\n  # type: int\n  pass\n",
    "async def g():\n  async with (a as b):  # type: int\n    pass\n",
]
for src in INVALID:
    try:
        ast.parse(src, type_comments=True)
    except SyntaxError as e:
        print(repr(src), type(e).__name__, e.msg, e.lineno, e.offset, e.end_lineno, e.end_offset)
# Errors CPython reports with end_offset -1 (no token end): message and line only.
for src in ["def f(): # type: () -> None\n  # type: () -> None\n  pass\n", "def f():\n  # type: int\n"]:
    try:
        ast.parse(src, type_comments=True)
    except SyntaxError as e:
        print(repr(src), type(e).__name__, e.msg, e.lineno)

