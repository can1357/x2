# tier: 6
# features: compiler, dis, cpython_suite
# expect: stdout
# Folds CPython 3.15's compiler guarantees and test_peepholer / test_positional_only_arg
# observe through dis: `not (a is b)` -> `a is not b` (and `in`), constant subscripts of
# tuples/str/bytes, `(1 + 2,)` as a constant tuple, and a list display that is only iterated
# or searched built as a tuple. Results must not change, including the lookups that raise.
import dis

WATCH = {"IS_OP", "CONTAINS_OP", "UNARY_NOT", "BUILD_LIST", "BUILD_TUPLE", "BINARY_OP"}


def ops(source, mode="eval"):
    code = compile(source, "<s>", mode)
    return [(i.opname, i.argval) for i in dis.get_instructions(code) if i.opname in WATCH]


for line in ("not a is b", "not a is not b", "not a in b", "not a not in b", "not (a == b)"):
    print(line, ops(line))
for expr in ("(1, )[0]", "(1, )[-1]", "(1 + 2, )[0]", "(1, (1, 2))[1][1]", "(1, 2)[2-1]",
             "(1, (1, 2))[1:6][0][2-1]", '"abc"[1]', '("a" + "b")[1]', '("a" * 10)[9]',
             'b"xyz"[2]', 'b"xyz"[::-1]', '"hello"[1:4]', '(1, 2, 3)[::2]', "(1,)[True]",
             "(1, )[1]", '"a"[-2]', "(1, (1, 2))[2:6][0][2-1]", "(1, 2)['a']", "(1, 2)[1:2:0]"):
    try:
        value = eval(expr)
    except Exception as e:
        value = type(e).__name__
    print(expr, repr(value), ops(expr))
print(ops("x = (1 + 2, 3 * 4)", "exec"))
print(ops("for x in [a, b]: pass", "exec"), ops("x in [a, b]"), ops("x in [a, *b]"))
print(ops("for x in [a, *b]: pass", "exec"), ops("[a, b]"))
a, b = 1, [2]
print(not a is b, not a in b, not a not in b, not 2 in b, [x for x in [a, b]], 3 in [a, *b])
for x in [a, b]:
    print(x)
