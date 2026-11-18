# tier: 6
# features: compiler, dis, cpython_suite
# expect: stdout
# A jump to a `return` returns in place (CPython inlines small exit blocks: test_peepholer
# test_elim_jump_to_return), `not not x` is one truth test (TO_BOOL), and -1 loads as
# CPython's common constant. Results and line events stay the same.
import dis
import sys


def choose(cond, true_value, false_value):
    return (true_value if cond
            else false_value)


def assign_then_return(cond, a, b):
    x = a if cond else b
    return x


def double_negation(x):
    return not not x, not not not x


def minus_one():
    return -1


for function in (choose, assign_then_return, double_negation, minus_one):
    names = [i.opname for i in dis.get_instructions(function)]
    print(function.__name__, names.count("RETURN_VALUE"), "JUMP_FORWARD" in names,
          names.count("UNARY_NOT"),
          [(i.opname, i.argval) for i in dis.get_instructions(function)
           if i.opname in ("LOAD_COMMON_CONSTANT", "LOAD_SMALL_INT")])

events = []


def tracer(frame, event, arg):
    if frame.f_code is assign_then_return.__code__:
        events.append((frame.f_code.co_name, event, frame.f_lineno - frame.f_code.co_firstlineno))
    return tracer


sys.settrace(tracer)
results = [assign_then_return(1, 1, 2), assign_then_return(0, 1, 2)]
sys.settrace(None)
print(results, choose(1, "t", "f"), choose(0, "t", "f"))
print(double_negation([]), double_negation([0]), minus_one())
print(events)
