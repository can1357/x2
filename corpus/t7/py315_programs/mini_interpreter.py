# tier: 7
# features: py315, ast, frozendict, match, comprehensions, unpacking, traceback
# expect: stdout
# A tiny expression language evaluated over frozendict environments, with
# starred list/dict comprehensions and 3.15 error hints.
import ast
import traceback

BUILTINS = frozendict(len=len, sum=sum, sorted=sorted, range=range, abs=abs)


class EvalError(Exception):
    pass


def evaluate(node, env):
    match node:
        case ast.Expression(body=body):
            return evaluate(body, env)
        case ast.Constant(value=value):
            return value
        case ast.Name(id=name):
            if name in env:
                return env[name]
            if name in BUILTINS:
                return BUILTINS[name]
            raise EvalError(f"unbound name {name!r}")
        case ast.BinOp(left=l, op=op, right=r):
            a, b = evaluate(l, env), evaluate(r, env)
            match op:
                case ast.Add():
                    return a + b
                case ast.Sub():
                    return a - b
                case ast.Mult():
                    return a * b
                case ast.BitOr():
                    return a | b
            raise EvalError(f"unsupported operator {type(op).__name__}")
        case ast.List(elts=elts):
            return [*(evaluate(e.value, env) if isinstance(e, ast.Starred) else [evaluate(e, env)]) for e in elts]
        case ast.Dict(keys=keys, values=values):
            return frozendict({**(evaluate(v, env) if k is None else {evaluate(k, env): evaluate(v, env)})
                               for k, v in zip(keys, values)})
        case ast.Call(func=func, args=args):
            return evaluate(func, env)(*[evaluate(a, env) for a in args])
        case ast.Attribute(value=value, attr=attr):
            return getattr(evaluate(value, env), attr)
        case ast.ListComp(elt=elt, generators=[ast.comprehension(target=ast.Name(id=var), iter=it, ifs=[])]):
            values = evaluate(it, env)
            if isinstance(elt, ast.Starred):
                return [*evaluate(elt.value, env | {var: v}) for v in values]
            return [evaluate(elt, env | {var: v}) for v in values]
        case ast.DictComp(key=key, value=None, generators=[ast.comprehension(target=ast.Name(id=var), iter=it)]):
            return frozendict({**evaluate(key, env | {var: v}) for v in evaluate(it, env)})
        case ast.DictComp(key=key, value=value, generators=[ast.comprehension(target=ast.Name(id=var), iter=it)]):
            return frozendict({evaluate(key, env | {var: v}): evaluate(value, env | {var: v}) for v in evaluate(it, env)})
        case _:
            raise EvalError(f"unsupported syntax {type(node).__name__}")


def run(src, env):
    try:
        tree = ast.parse(src, mode="eval")
        return repr(evaluate(tree, env))
    except SyntaxError as exc:
        return f"SyntaxError: {exc.msg}"
    except EvalError as exc:
        return f"EvalError: {exc}"
    except Exception as exc:
        return traceback.format_exception_only(exc)[-1].strip()


env = frozendict(xs=[1, 2, 3], rows=[[1, 2], [3], []], cfg={"a": 1}, more=[{"b": 2}, {"a": 3}], n=4)
programs = [
    "xs + [10, *xs]",
    "[*r for r in rows]",
    "[x * x for x in xs]",
    "{**m for m in more}",
    "{'k': n, **cfg}",
    "{x: x * 2 for x in xs}",
    "sum([*range(x) for x in xs])",
    "sorted([*r for r in rows]) | [1]",
    "xs.push(4)",
    "cfg.keySet()",
    "nothing + 1",
    "[**m for m in more]",
    "[*x for x in n]",
    "lambda: 1",
    "{**m for m in xs}",
]
for src in programs:
    print(f"{src:34} => {run(src, env)}")
print(env)
print(env == frozendict(env), (env | {}) == env, type(env | {}).__name__)
