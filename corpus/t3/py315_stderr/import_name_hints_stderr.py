# tier: 3
# features: py315, traceback, nameerror, import, subprocess
# expect: stdout
# Uncaught NameError/ModuleNotFoundError tracebacks with 3.15 hints.
import re, subprocess, sys
def run(src, *flags):
    proc = subprocess.run([sys.executable, *flags, "-c", src], capture_output=True, text=True)
    print(f"--- exit {proc.returncode}: {src!r} {list(flags)}")
    print(re.sub(r" at 0x[0-9a-fA-F]+", " at ADDR", proc.stderr), end="")
run("x\u00e9 = 1\nx\u00e8")
run("import collectons")
run("import nosuchmodule_q", "-S")
run("import sys; sys.modules['_bisect'] = None; import _bisect")
run("def f():\n    return math.tau\nf()")
