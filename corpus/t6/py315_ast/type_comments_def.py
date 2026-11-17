# tier: 6
# features: py315, ast, type_comments
# expect: stdout
# ast.parse(type_comments=True) on def headers, parameters, for and with.
import ast

VALID = [
    "def f(a, # type: int\n  b):\n  # type: (...) -> None\n  pass\n",
    "def f(a,  b):  # type: (int, int) -> None\n  pass\n",
    "def f(a,  b # type: int\n):\n  pass\n",
    "def f(a,  b, # type: int\n):\n  pass\n",
    "def f(\n  a, # type: int\n  *args, # type: str\n  **kw # type: x\n):\n  pass\n",
    "def f(a, # type: int\n b # type: int\n ): pass\n",
    "def f(*, a # type: int\n ): pass\n",
    "def f(a: int = 1 # type: int\n ): pass\n",
    "def f(a, # type: int\n /): pass\n",
    "def f(a, # type: int\n): # type: () -> None\n  pass\n",
    "def f():\n  # type: () -> None\n\n  pass\n",
    "def f():\n\n  # type: () -> None\n  pass\n",
    "def f():\n  # type: () -> None\n\n\n  pass\n",
    "def f(): # type: int\n\n  pass\n",
    "def f():\n  # type: ignore\n  pass\n",
    "def f():  \\\n  # type: () -> None\n  pass\n",
    "def f():\n  # type: () -> None\n  'doc'\n",
    "@d\ndef f(): # type: () -> None\n  pass\n",
    "class A:\n  def f(self):\n    # type: () -> None\n    pass\n",
    "async def g():  # type: () -> int\n  pass\n",
    "for x in y:  # type: int\n  pass\n",
    "async def g():\n  async for x in y:  # type: int\n    pass\n  async with a as b:  # type: int\n    pass\n",
    "async def g():\n  async with a:  # type: int\n    pass\n",
    "with a as b:  # type: int\n  pass\n",
    "with (a as b):  # type: int\n  pass\n",
    "if 1:\n  x = 1  # type: int\n",
]
for src in VALID:
    print(repr(src))
    print(ast.dump(ast.parse(src, type_comments=True), include_attributes=True))
