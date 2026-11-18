# tier: 6
# features: ast, cpython_suite
# expect: stdout
# CPython 3.15's AST constructor: missing required fields and unknown keywords are
# TypeErrors (fully qualified names), abstract node classes warn, __replace__ goes through
# the constructor; the validator checks comprehension generators before the element and
# argument annotations before the default counts (test_ast).
import ast
import warnings


def attempt(label, action):
    try:
        with warnings.catch_warnings(record=True) as caught:
            warnings.simplefilter("always")
            result = action()
        shown = ast.dump(result) if isinstance(result, ast.AST) else result
        print(label, "->", shown, [str(w.message) for w in caught])
    except Exception as error:
        # Not the SyntaxError location: x2's feature_version errors carry none.
        text = error.msg if isinstance(error, SyntaxError) else error
        print(label, "!!", type(error).__name__, text)


class Custom(ast.AST):
    _fields = ("a", "b", "c")
    _field_types = {"a": int, "b": int | None, "c": list[int]}


attempt("Name()", lambda: ast.Name())
attempt("BinOp(left)", lambda: ast.BinOp(left=ast.Constant(1)))
attempt("FunctionDef()", lambda: ast.FunctionDef())
attempt("Name extra", lambda: ast.Name("x", foo=1))
attempt("Name twice", lambda: ast.Name("x", id="y"))
attempt("AST(1)", lambda: ast.AST(1))
attempt("operator()", lambda: ast.operator())
attempt("Name ctx", lambda: ast.Name("x").ctx)
attempt("Custom()", lambda: Custom())
attempt("Custom(1)", lambda: Custom(1))
node = ast.Name("x")
del node.id
attempt("replace missing", lambda: node.__replace__())
attempt("replace unknown", lambda: ast.Name("x").__replace__(unknown=1))
attempt("replace ok", lambda: ast.Name("x").__replace__(id="y"))
store = ast.comprehension(ast.Name("x", ast.Load()), ast.Name("y", ast.Load()), [], 0)
comp = ast.Expression(ast.ListComp(ast.Name("x", ast.Store()), [store]))
attempt("validate comp", lambda: compile(ast.fix_missing_locations(comp), "<s>", "eval"))
args = ast.arguments([], [], None, [ast.arg("x", ast.Name("x", ast.Store()))], [], None, [])
lam = ast.Expression(ast.Lambda(args, ast.Constant(1)))
attempt("validate args", lambda: compile(ast.fix_missing_locations(lam), "<s>", "eval"))
bad = ast.Expression(ast.Constant(frozenset({(1, int)})))
attempt("frozenset item", lambda: compile(ast.fix_missing_locations(bad), "<s>", "eval"))
source = "try:\n    pass\nexcept A, B:\n    pass\n"
attempt("pep758 3.13", lambda: ast.parse(source, feature_version=(3, 13)))
attempt("pep758 3.14", lambda: len(ast.parse(source, feature_version=(3, 14)).body))
alias = ast.alias(name="sys", lineno=0, col_offset=0)
for attrs in ({"lineno": -2, "col_offset": 0}, {"lineno": 3, "col_offset": -1,
                                                "end_lineno": 3, "end_col_offset": 4}):
    tree = ast.Module([ast.Import([alias], **attrs)], [])
    attempt(f"positions {attrs}", lambda: type(compile(tree, "<s>", "exec")).__name__)
