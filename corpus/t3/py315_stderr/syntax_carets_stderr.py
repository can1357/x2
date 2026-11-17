# tier: 3
# features: py315, traceback, syntaxerror, unicode, subprocess
# expect: stdout
# Caret placement with tabs, wide characters and combining characters.
import re, subprocess, sys
def run(src, *flags):
    proc = subprocess.run([sys.executable, *flags, "-c", src], capture_output=True, text=True)
    print(f"--- exit {proc.returncode}: {src!r} {list(flags)}")
    print(re.sub(r" at 0x[0-9a-fA-F]+", " at ADDR", proc.stderr), end="")
run("if True:\n\tx = 1 $ 2")
run('x = "\u6f22\u5b57" $ 1')
run('x = "e\u0301e\u0301" + 1')
run('y = ["\u6f22", 1]\nz = y[0] + y[1]')
run("lazy import json\ndef f():\n    lazy import os")
