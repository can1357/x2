# tier: 6
# features: py315, ast, type_comments
# expect: stdout
# type comments without the flag, through compile(), with feature_version and in func_type mode.
import ast

# Without the flag type comments are ordinary comments.
print(ast.dump(ast.parse("x = 1 # type: int\n# type: ignore\n# type: bogus\n")))
# compile() with PyCF_TYPE_COMMENTS checks placement too.
print(ast.dump(compile("x = 1 # type: int\n", "<s>", "exec", ast.PyCF_ONLY_AST | ast.PyCF_TYPE_COMMENTS)))
try:
    compile("# type: int\n", "<s>", "exec", ast.PyCF_TYPE_COMMENTS)
except SyntaxError as e:
    print("compile:", e.msg, e.lineno, e.offset)
ns = {}
exec(compile("x = 1 # type: int\n", "<s>", "exec", ast.PyCF_TYPE_COMMENTS), ns)
print(ns["x"])

# mypy parses with an explicit feature_version.
for fv in [(3, 4), (3, 7), (3, 8), (3, 15)]:
    for src in ["x = 1 # type: int\n", "def f(a, # type: int\n): # type: (...) -> None\n  pass\n",
                "async def f(): # type: () -> None\n  pass\n"]:
        try:
            print(fv, ast.dump(ast.parse(src, "<m>", "exec", type_comments=True, feature_version=fv)))
        except SyntaxError as e:
            print(fv, "SyntaxError", e.msg)

# func_type mode.
for src in ["(int, str) -> None", "(*int, **str) -> None", "() -> x # type: int"]:
    try:
        print(ast.dump(ast.parse(src, mode="func_type", type_comments=True), include_attributes=True))
    except SyntaxError as e:
        print("SyntaxError", e.msg)

tree = ast.parse("x = 1  # type: ignore[attr]\n", type_comments=True)
ti = tree.type_ignores[0]
print(type(ti).__name__, ti._fields, ti.lineno, repr(ti.tag))
print(ast.unparse(ast.parse("x = 1  # type: int\n", type_comments=True)))
