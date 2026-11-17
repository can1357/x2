# tier: 6
# features: pdb, settrace, monitoring
# expect: stdout
# A debugger started inside a call stops on the caller's line of that call, as breakpoint() does.
import io
import re
import pdb
import sys

def scripted(backend):
    out = io.StringIO()
    debugger = pdb.Pdb(stdin=io.StringIO("p a\nn\nc\n"), stdout=out, backend=backend)
    debugger.use_rawinput = False

    def work():
        a = 1
        debugger.set_trace()
        b = a + 1
        return b

    work()
    sys.settrace(None)
    return [re.sub(r"> \S*\((\d+)\)", r"> (\1)", line) for line in out.getvalue().splitlines()]

for backend in ("settrace", "monitoring"):
    print(backend, scripted(backend))

def opcode_lines():
    seen = []
    def tracer(frame, event, arg):
        if frame.f_code is caller.__code__ and event in ("opcode", "line"):
            seen.append((event, frame.f_lineno - caller.__code__.co_firstlineno))
        return tracer
    def start():
        frame = sys._getframe(1)
        frame.f_trace = tracer
        frame.f_trace_opcodes = True
        sys.settrace(tracer)
    def caller():
        start()
        x = len("ab")
        sys.settrace(None)
        return x
    caller()
    return seen[:3]

print(opcode_lines())
