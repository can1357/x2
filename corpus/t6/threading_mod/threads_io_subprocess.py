# tier: 6
# features: threading, subprocess, os
# expect: stdout
# Child processes started and waited for from several threads at once: subprocess.run with
# captured output, Popen.communicate feeding stdin, os.waitpid blocking in a thread while the
# main thread talks to the child over a pipe.
import os
import subprocess
import sys
import threading

results = {}


def run(n):
    code = f"import sys; print({n} * 7); print('err', file=sys.stderr)"
    done = subprocess.run([sys.executable, "-c", code], capture_output=True, text=True)
    results[n] = (done.returncode, done.stdout, done.stderr)


ts = [threading.Thread(target=run, args=(n,)) for n in range(4)]
for t in ts:
    t.start()
for t in ts:
    t.join()
print(sorted(results.items()))

echoes = []


def echo(n):
    child = subprocess.Popen([sys.executable, "-c", "import sys; sys.stdout.write(sys.stdin.read()[::-1])"],
                             stdin=subprocess.PIPE, stdout=subprocess.PIPE)
    out, _ = child.communicate(b"abc%d" % n * 1000)
    echoes.append((n, len(out), out[:5], child.returncode))


ts = [threading.Thread(target=echo, args=(n,)) for n in range(3)]
for t in ts:
    t.start()
for t in ts:
    t.join()
print(sorted(echoes))

child = subprocess.Popen([sys.executable, "-c", "import sys; print(sys.stdin.readline().upper(), end='')"],
                         stdin=subprocess.PIPE, stdout=subprocess.PIPE)
status = []
waiter = threading.Thread(target=lambda: status.append(os.waitpid(child.pid, 0)[1]))
waiter.start()
threading.Event().wait(0.05)
child.stdin.write(b"from main\n")
child.stdin.close()
print(child.stdout.read())
waiter.join()
child.stdout.close()
print(status, os.waitstatus_to_exitcode(status[0]))
