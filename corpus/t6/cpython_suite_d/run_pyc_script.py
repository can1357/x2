# tier: 6
# features: import, cli, subprocess, cpython_suite
# expect: stdout
# `python script.pyc` runs the compiled code with a SourcelessFileLoader as
# `__main__.__loader__` (CPython's run_pyc_file; test_cmd_line_script test_script_compiled);
# a .pyc with another magic number is "Bad magic number in .pyc file".
import os
import py_compile
import subprocess
import sys
import tempfile

root = tempfile.mkdtemp()
source = os.path.join(root, "script.py")
with open(source, "w") as handle:
    handle.write(
        "import sys\n"
        "print(type(__loader__).__name__, os_name(__file__), __spec__, sys.argv[1:])\n"
        .replace("os_name(__file__)", "__file__.rsplit('/', 1)[-1]")
    )
compiled = os.path.join(root, "script.pyc")
py_compile.compile(source, cfile=compiled)
os.remove(source)
run = subprocess.run([sys.executable, compiled, "a", "b"], capture_output=True, text=True)
print(run.returncode, run.stdout.strip(), run.stderr.strip())

foreign = os.path.join(root, "foreign.pyc")
with open(foreign, "wb") as handle:
    handle.write(b"\x00\x00\r\n" + bytes(12) + b"junk")
run = subprocess.run([sys.executable, foreign], capture_output=True, text=True)
print(run.returncode, run.stdout.strip(), run.stderr.strip().splitlines()[-1])
