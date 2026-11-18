# tier: 6
# features: sys_module, cpython_suite
# expect: stdout
# sys.excepthook with a non-exception value prints CPython's TypeError line; an uncaught
# SystemExit with a str code goes through sys.stderr (backslashreplace for surrogates);
# sys.thread_info.lock is 'pymutex' (test_sys).
import io, subprocess, sys
err = io.StringIO()
old, sys.stderr = sys.stderr, err
sys.excepthook(1, '1', 1)
sys.stderr = old
print(repr(err.getvalue()))
print(sys.thread_info.lock)
r = subprocess.run([sys.executable, '-c', 'import sys; sys.exit("surrogates:\\udcff")'],
                   capture_output=True)
print(r.returncode, r.stderr)
