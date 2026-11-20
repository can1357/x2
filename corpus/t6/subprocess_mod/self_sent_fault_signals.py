# tier: 6
# features: signal, subprocess, os
# expect: stdout
# A fault signal a process sends itself (kill, raise_signal, faulthandler enabled or not)
# ends it with the default action, as for any other signal: nothing must swallow it.
import signal, subprocess, sys
child = r"""
import os, resource, signal, sys

# Linux ignores a zero soft limit for piped core dumps but skips them at one.
# Keep the hard limit unchanged, including when it is already zero.
_, hard_core = resource.getrlimit(resource.RLIMIT_CORE)
soft_core = 1 if sys.platform == 'linux' and hard_core != 0 else 0
resource.setrlimit(resource.RLIMIT_CORE, (soft_core, hard_core))

how, name = sys.argv[1], sys.argv[2]
number = getattr(signal, name)
if how.startswith('faulthandler'):
    import faulthandler
    faulthandler.enable()
    if how == 'faulthandler-off':
        faulthandler.disable()
if how == 'raise':
    signal.raise_signal(number)
else:
    os.kill(os.getpid(), number)
print('survived', name)
"""
for how in ('kill', 'raise', 'faulthandler-on', 'faulthandler-off'):
    for name in ('SIGSEGV', 'SIGBUS', 'SIGILL', 'SIGFPE', 'SIGABRT', 'SIGTRAP'):
        result = subprocess.run([sys.executable, '-c', child, how, name],
                                capture_output=True, text=True)
        killed = -result.returncode == getattr(signal, name)
        print(how, name, killed, result.stdout.strip())
