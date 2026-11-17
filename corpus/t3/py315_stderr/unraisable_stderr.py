# tier: 3
# features: py315, unraisable, exception_groups, subprocess
# expect: stdout
# Unraisable exceptions from finalizers print full tracebacks, causes, notes and groups.
import re, subprocess, sys
def run(src, *flags):
    proc = subprocess.run([sys.executable, *flags, "-c", src], capture_output=True, text=True)
    print(f"--- exit {proc.returncode}: {src!r} {list(flags)}")
    print(re.sub(r" at 0x[0-9a-fA-F]+", " at ADDR", proc.stderr), end="")
PRELUDE = "import gc\nclass D:\n    def __del__(self):\n"
run(PRELUDE + "        raise ValueError('in del')\nd = D()\ndel d\ngc.collect()\nprint('after')")
run(PRELUDE + "        try:\n            1/0\n        except ZeroDivisionError as e:\n"
    "            err = KeyError('k')\n            err.add_note('a note')\n            raise err from e\n"
    "d = D()\ndel d\ngc.collect()")
run(PRELUDE + "        raise ExceptionGroup('eg', [ValueError(1), TypeError(2)])\nd = D()\ndel d\ngc.collect()")
