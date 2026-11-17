# tier: 6
# features: ast, match
# expect: stdout
# ast.parse(optimize>0) folds match-case value patterns and mapping keys
# (fold_const_match_patterns); optimize=2 replaces a lone docstring with a
# Pass spanning the word `pass` (test_ast).
import ast

for pattern in ["-0", "-0.1j", "1 + 2j", "1.1 - 2.1j", "-0 - 1j", "{-0.1 + 1.1j: 0}",
                "[-0, (-0.1, -0j)]", "1", "a.b", "-1j"]:
    src = f"match 0:\n case {pattern}: pass"
    for optimize in (0, 1):
        tree = ast.parse(src, optimize=optimize)
        print(optimize, ast.dump(tree.body[0].cases[0].pattern))

tree = ast.parse("match 0:\n case 1+2j: pass", optimize=1)
value = tree.body[0].cases[0].pattern.value
print(value.lineno, value.col_offset, value.end_lineno, value.end_col_offset)

for src in ['class A:\n    """Doc"""\n', 'def f():\n    """\n    Doc\n    """\n']:
    for optimize in (0, 2):
        node = ast.parse(src, optimize=optimize).body[0].body[0]
        print(optimize, type(node).__name__, vars(node) if optimize else node.lineno)
