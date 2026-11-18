# tier: 6
# features: signal, threading, subprocess
# expect: stdout
# A signal a process sends itself while its threads block it stays pending (sigpending)
# until a thread unblocks it; the handler then runs before pthread_sigmask returns. No helper
# thread of the runtime may take it instead. Run in a child: it signals its own pid.
import subprocess, sys
CHILD = '''import os, signal, threading
calls = []
def handler(signum, frame):
    calls.append(signum == signal.SIGUSR1)
    raise ZeroDivisionError('handled')
signal.signal(signal.SIGUSR1, handler)
old = signal.pthread_sigmask(signal.SIG_BLOCK, [signal.SIGUSR1])
print(signal.SIGUSR1 in old)
os.kill(os.getpid(), signal.SIGUSR1)
print(sorted(signal.sigpending()) == [signal.SIGUSR1], calls)
try:
    signal.pthread_sigmask(signal.SIG_UNBLOCK, [signal.SIGUSR1])
except ZeroDivisionError as e:
    print('raised', e)
print(signal.sigpending() == set(), calls)
signal.pthread_sigmask(signal.SIG_BLOCK, [signal.SIGUSR1])
def worker():
    signal.pthread_sigmask(signal.SIG_BLOCK, [signal.SIGUSR1])
    os.kill(os.getpid(), signal.SIGUSR1)
thread = threading.Thread(target=worker)
thread.start()
thread.join()
print(sorted(signal.sigpending()) == [signal.SIGUSR1], calls)
try:
    signal.pthread_sigmask(signal.SIG_UNBLOCK, [signal.SIGUSR1])
except ZeroDivisionError as e:
    print('raised', e)
print(calls)
'''
result = subprocess.run([sys.executable, '-c', CHILD], capture_output=True, text=True)
print(result.returncode, result.stderr.splitlines()[-1:])
print(result.stdout, end='')
