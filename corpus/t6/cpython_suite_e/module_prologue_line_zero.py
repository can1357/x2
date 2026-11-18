# tier: 6
# features: code, tracing, cpython_suite
# expect: stdout
# A module's prologue is at line 0: co_lines() of module code starts with line 0, an empty
# module is all line 0, and the 'call' trace event of a module frame shows line 0
# (test_pdb test_empty_file).
import sys

for mode, source in (("exec", ""), ("exec", "\n\nx = 1\n"), ("eval", "1"), ("single", "y = 2\n")):
    code = compile(source, "<m>", mode)
    lines = list(code.co_lines())
    print(mode, repr(source), lines[0][2], lines[-1][2])


def tracer(frame, event, arg):
    if frame.f_code.co_filename == "<m>":
        print(" ", event, frame.f_lineno)
    return tracer


for source in ("", "z = 3\n"):
    code = compile(source, "<m>", "exec")
    sys.settrace(tracer)
    exec(code, {})
    sys.settrace(None)
