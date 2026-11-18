# tier: 6
# features: sys, subprocess, traceback
# expect: stdout
# An uncaught exception's traceback goes to sys.stderr as the program left it (a replaced
# stream, a missing excepthook, a failing one), not to file descriptor 2.
import subprocess, sys
CHILD = '''import io, sys
mode = sys.argv[1]
real = sys.stderr
sys.stderr = io.StringIO()
if mode == 'missing':
    del sys.excepthook
elif mode == 'failing':
    def hook(*args):
        raise ValueError('hook broke')
    sys.excepthook = hook
import atexit
atexit.register(lambda: real.write('captured:' + repr(sys.stderr.getvalue().splitlines()[::4]) + '\\n'))
raise KeyError('boom')
'''
for mode in ('default', 'missing', 'failing'):
    result = subprocess.run([sys.executable, '-c', CHILD, mode], capture_output=True, text=True)
    print(mode, result.returncode, result.stdout, result.stderr.splitlines())
