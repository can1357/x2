# tier: 6
# features: py315, ast, lazy_import
# expect: stdout
# ast nodes for lazy imports carry is_lazy; unparse round-trips them.
import ast
for src in ["import a", "lazy import a.b as c, d", "from m import x", "lazy from .m import x as y",
            "lazy from . import z", "lazy from ..pkg import (p, q)"]:
    tree = ast.parse(src)
    node = tree.body[0]
    print(type(node).__name__, node.is_lazy, ast.unparse(tree))
print(ast.dump(ast.parse("lazy import a.b as c")))
print(ast.dump(ast.parse("lazy from .m import x", mode="exec"), include_attributes=False))
print(ast.Import._fields, ast.ImportFrom._fields)
built = ast.Import(names=[ast.alias(name="json")], is_lazy=1)
print(ast.unparse(built), ast.Import(names=[ast.alias(name="j")]).is_lazy)
mod = ast.Module(body=[ast.ImportFrom(module="os", names=[ast.alias(name="sep")], level=0, is_lazy=1)], type_ignores=[])
ns = {"__name__": "built"}
exec(compile(ast.fix_missing_locations(mod), "<ast>", "exec"), ns)
print(type(ns["sep"]).__name__)
print(ast.dump(ast.parse("[*x for x in y]").body[0].value))
print(ast.dump(ast.parse("{**d for d in ds}").body[0].value))
print(ast.unparse(ast.parse("{**d for d in ds}")), ast.unparse(ast.parse("(*a for a in b)")))
