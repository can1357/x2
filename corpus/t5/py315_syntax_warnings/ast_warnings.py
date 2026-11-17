# tier: 5
# features: syntaxwarning, ast, warnings
# expect: stdout
# ast.parse issues the parser's warnings; compiling an AST issues the AST-level ones.
import ast, warnings
with warnings.catch_warnings(record=True) as caught:
    warnings.simplefilter("always")
    ast.parse("x = '\\d'\ny = x is 1\ntry:\n    pass\nfinally:\n    return 1", "parsed.py")
    print([(w.category.__name__, w.lineno, w.filename) for w in caught])
with warnings.catch_warnings(record=True) as caught:
    warnings.simplefilter("always")
    ast.parse("x = '\\d'", feature_version=(3, 11))
    print([w.category.__name__ for w in caught])
# Compiling an AST issues the AST-level warnings.
tree = ast.parse("y = x is 1\nfor i in x:\n    try:\n        pass\n    finally:\n        continue")
with warnings.catch_warnings(record=True) as caught:
    warnings.simplefilter("always")
    compile(tree, "tree.py", "exec")
    print([(w.lineno, str(w.message)) for w in caught])
