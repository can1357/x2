# tier: 6
# features: ast, compile, cpython_suite
# expect: stdout
# compile(..., ast.PyCF_OPTIMIZED_AST) optimizes at the given level, 0 included: `__debug__`
# becomes Constant(True) at level 0 and Constant(False) at 1 and 2; docstrings go at level 2;
# a plain PyCF_ONLY_AST keeps the name (test_builtin test_compile_ast).
import ast

source = 'def f():\n    "doc"\n    return __debug__\nx = __debug__\n'
for optimize in (-1, 0, 1, 2):
    tree = compile(source, "<s>", "exec", ast.PyCF_OPTIMIZED_AST, optimize=optimize)
    print(optimize, ast.dump(tree.body[1].value), len(tree.body[0].body),
          ast.dump(tree.body[0].body[-1].value))
plain = compile(source, "<s>", "exec", ast.PyCF_ONLY_AST)
print(ast.dump(plain.body[1].value), len(plain.body[0].body))
print(ast.dump(ast.parse("__debug__", optimize=1).body[0].value))
again = compile(plain, "<s>", "exec", ast.PyCF_OPTIMIZED_AST, optimize=0)
print(ast.dump(again.body[1].value))
