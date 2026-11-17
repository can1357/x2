# tier: 3
# features: py315, traceback, attributeerror, subprocess
# expect: stdout
# Uncaught AttributeError tracebacks with 3.15 hints, captured from a child process.
import re, subprocess, sys
def run(src, *flags):
    proc = subprocess.run([sys.executable, *flags, "-c", src], capture_output=True, text=True)
    print(f"--- exit {proc.returncode}: {src!r} {list(flags)}")
    print(re.sub(r" at 0x[0-9a-fA-F]+", " at ADDR", proc.stderr), end="")
run("import collections; collections.OrderedDcit")
run("[].push(1)")
run("(1,).append(2)")
run("1.5.__or__")
run("class Inner:\n    val = 1\nclass Outer:\n    def __init__(self):\n        self.inner = Inner()\nOuter().val")
run("frozendict(a=1).update(b=2)")
