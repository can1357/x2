# tier: 6
# features: pdb, tracing, cpython_suite
# expect: stdout
# `breakpoint()` stops at the next instruction that has a line: after a call whose value an
# `and`/`or`/conditional expression statement discards, that is the next line, as CPython's
# `POP_TOP` at their join has no line (test_pdb gh-127321); after a call in an `if` body it
# is the call's own line.
import io
import pdb

SOURCE = """
def f(p):
    [1, 2] and p.set_trace()
    a = 1
    0 or p.set_trace()
    b = 2
    p.set_trace() if a else 0
    c = 3
    if a:
        p.set_trace()
    d = 4
"""
namespace = {}
exec(compile(SOURCE, "<t>", "exec"), namespace)
out = io.StringIO()
debugger = pdb.Pdb(stdin=io.StringIO("continue\n" * 4), stdout=out, nosigint=True, readrc=False)
namespace["f"](debugger)
for line in out.getvalue().splitlines():
    print(line.replace("(Pdb) ", "(Pdb)|"))
