# RUN: %s %t
# ENV: X=process-x
# STDOUT: x2_os_state.out
# ONLY: native-unix

import _interpreters
import os
import sys

root = os.path.realpath(sys.argv[1])
before = os.getcwd()
interp = _interpreters.create("legacy")
setup = f"""
import _x2, os
_x2.private_os_state(cwd={root!r}, environ={{"X": "private-x", "PATH": "/usr/bin:/bin"}})
"""
assert _interpreters.exec(interp, setup) is None
failure = _interpreters.exec(interp, "os.execv('missing-program', ['missing-program'])")
assert failure is not None and failure.type.__name__ == "FileNotFoundError", failure
assert os.getcwd() == before
sys.stdout.flush()
_interpreters.exec(interp, f"""os.execv('/bin/sh', ['sh', '-c', 'test "$(pwd)" = "$1" && echo "$X"', 'sh', {root!r}])""")
raise SystemExit("execv returned")
