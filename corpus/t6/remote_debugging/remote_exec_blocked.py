# tier: 6
# features: remote_debugging, sys_module, subprocess, threading
# expect: stdout
# sys.remote_exec to a main thread blocked in time.sleep, Event.wait, Lock.acquire, join,
# select or a pipe read inside a loop: the call is not interrupted (CPython); the script
# runs once it returns, before the loop's next wait ends.
import os, subprocess, sys, tempfile, threading
CHILD = '''import select, sys, threading, time
mode = sys.argv[1]
start = time.monotonic()
def hook(event, args):
    if event == 'cpython.remote_debugger_script':
        print('ran', 'after the call' if time.monotonic() - start >= 0.8 else 'early')
sys.addaudithook(hook)
lock = threading.Lock()
lock.acquire()
print('ready', flush=True)
for i in range(2):
    if mode == 'sleep':
        time.sleep(0.8)
    elif mode == 'event':
        threading.Event().wait(0.8)
    elif mode == 'lock':
        lock.acquire(timeout=0.8)
    elif mode == 'join':
        thread = threading.Thread(target=time.sleep, args=(0.8,))
        thread.start()
        thread.join()
    elif mode == 'select':
        select.select([], [], [], 0.8)
    elif mode == 'read':
        sys.stdin.readline()
print('next statement', flush=True)
'''
directory = tempfile.mkdtemp()
child_path = os.path.join(directory, 'child.py')
with open(child_path, 'w') as f:
    f.write(CHILD)
script = os.path.join(directory, 'script.py')
with open(script, 'w') as f:
    f.write('pass\n')
for mode in ['sleep', 'event', 'lock', 'join', 'select', 'read']:
    child = subprocess.Popen([sys.executable, child_path, mode], stdin=subprocess.PIPE,
                             stdout=subprocess.PIPE, text=True)
    print(mode, child.stdout.readline().strip())
    threading.Event().wait(0.3)
    sys.remote_exec(child.pid, script)
    if mode == 'read':
        for _ in range(2):
            threading.Event().wait(0.6)
            child.stdin.write('line\n')
            child.stdin.flush()
    out, _ = child.communicate()
    print(' ', out.strip().replace('\n', ' / '), child.returncode)
