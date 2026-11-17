# tier: 6
# features: compile, ast, codeop, recursion
# expect: stdout
# Sources nested past the parser's and compiler's limits raise instead of
# overflowing the native stack (test_code_module.test_compile_error).
import ast
import codeop

CASES = [
    ("unary", "-" * 100_000 + "1"),
    ("not", "not " * 100_000 + "1"),
    ("power", "**".join(["2"] * 100_000)),
    ("lambda", "lambda:" * 100_000 + "1"),
    ("ternary", "1 if 1 else " * 100_000 + "1"),
    ("attribute", "a" + ".b" * 100_000),
    ("addition", "1" + "+1" * 100_000),
    ("call", "f" + "()" * 100_000),
    ("subscript", "a" + "[0]" * 100_000),
]

for name, source in CASES:
    for label, run in [
        ("compile", lambda: compile(source, "<s>", "eval")),
        ("ast.parse", lambda: ast.parse(source)),
        ("codeop", lambda: codeop.compile_command(source, "<s>", "eval")),
    ]:
        try:
            run()
            print(name, label, "compiled")
        except (MemoryError, RecursionError) as error:
            print(name, label, type(error).__name__)

# Below the limits everything still compiles.
print(eval("-" * 500 + "1"), eval("not " * 501 + "0"))
print(len(ast.dump(ast.parse("a" + ".b" * 200))))
