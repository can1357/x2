# tier: 6
# features: remote_debugging, sys_module, subprocess
# expect: stdout
# sys.remote_exec: the child's main thread runs the script at its next poll, inside the frame
# it was running (sys._getframe(1)), after the cpython.remote_debugger_script audit event; a
# failing script goes to sys.unraisablehook; argument errors are raised by the caller.
import os, subprocess, sys, tempfile
CHILD = '''import sys
def hook(event, args):
    if 'remote' in event:
        print('audit', event, args[0].endswith('.py'), flush=True)
sys.addaudithook(hook)
def unraisable(info):
    print('unraisable', info.err_msg.split()[:4], type(info.exc_value).__name__, flush=True)
sys.unraisablehook = unraisable
state = []
def spin():
    while len(state) < 2:
        pass
print('ready', flush=True)
spin()
print('state', state, flush=True)
'''
directory = tempfile.mkdtemp()
def script(name, text):
    path = os.path.join(directory, name)
    with open(path, 'w') as f:
        f.write(text)
    return path
child_path = script('child.py', CHILD)
first = script('first.py', 'import sys, __main__\n'
               'frame = sys._getframe(1)\n'
               '__main__.state.append((frame.f_code.co_name, sorted(k for k in globals() if k != "__builtins__")))\n'
               'print("first ran", flush=True)\n')
failing = script('failing.py', 'import __main__\n__main__.state.append("failing")\n1/0\n')
child = subprocess.Popen([sys.executable, child_path], stdout=subprocess.PIPE, text=True)
print(child.stdout.readline().strip())
sys.remote_exec(child.pid, first)
for line in iter(child.stdout.readline, ''):
    print(line.strip())
    if line.startswith('first ran'):
        break
sys.remote_exec(child.pid, failing.encode())
print(child.wait(), child.stdout.read())
for args in [(child.pid, os.path.join(directory, 'missing.py')), (child.pid, 5),
             (child.pid, 'a\0b'), ('x', first)]:
    try:
        sys.remote_exec(*args)
    except (OSError, TypeError, ValueError) as e:
        print(type(e).__name__, e)
try:
    sys.remote_exec(child.pid, first)
except Exception as e:
    print(type(e).__name__)
