# tier: 6
# features: py315, ast, type_comments
# expect: stdout
# ast.parse(type_comments=True) on assignments: type_comment, positions, type_ignores tags.
import ast

VALID = [
    "x = 1  # type: int\n",
    "x = 1; y = 2  # type: int\n",
    "x = y = 1  # type: List[int]\n",
    "x = yield  # type: int\n",
    "x = *a,  # type: int\n",
    "[x] = 1  # type: int\n",
    "x = 1 \\\n  # type: int\n",
    "x = 1  #type:   int  \n",
    "x = 1 # type:\tint\n",
    "x = 1 #\ttype: int\n",
    "x = 1  # type: \n",
    "x = 1  # type: int # type: str\n",
    "x = 1  # foo # type: int\n",
    "x = 1  # type: ignorex\n",
    "x = 1 #type:ignore\u00e9\n",
    "x = 1  # type: ignore\n",
    "x = 1  # type: ignore[abc, d]  \n",
    "x = 1  # type:ignore\n",
    "x = 1 #type: ignore_x\n",
    "x = 1 #type: ignore#\n",
    "x=1  # type: ignore",
    "# type: ignore\n",
    "x=1\n  # type: ignore[a]\ny=2\n",
    "x=1\n# type: ignore",
    "x = [1, # type: ignore\n 2]\n",
]
for src in VALID:
    print(repr(src))
    print(ast.dump(ast.parse(src, type_comments=True), include_attributes=True))
