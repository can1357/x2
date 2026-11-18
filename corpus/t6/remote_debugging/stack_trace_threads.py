# tier: 6
# features: remote_debugging, threading, subprocess
# expect: stdout
# RemoteUnwinder(pid).get_stack_trace() of a child blocked in nested calls on two threads:
# the main thread only by default, every thread with all_threads=True (newest first), the
# thread holding the GIL with only_active_thread=True (none: both are blocked).
import os, subprocess, sys, tempfile, _remote_debugging as rd
CHILD = '''import sys, threading
ready = threading.Event()
def leaf(stream):
    return stream.readline()
def middle(stream):
    return leaf(stream)
def worker(event):
    ready.set()
    event.wait()
event = threading.Event()
thread = threading.Thread(target=worker, args=(event,))
thread.start()
ready.wait()
print("ready", flush=True)
middle(sys.stdin)
event.set()
'''
path = os.path.join(tempfile.mkdtemp(), 'child.py')
with open(path, 'w') as f:
    f.write(CHILD)
child = subprocess.Popen([sys.executable, path], stdin=subprocess.PIPE,
                         stdout=subprocess.PIPE, text=True)
print(child.stdout.readline().strip())
def mine(frames):
    return [(f.funcname, f.location.lineno, f.location.end_lineno, f.location.col_offset,
             f.location.end_col_offset) for f in frames if f.filename == path]
def settled(**options):
    for _ in range(100000):
        result = rd.RemoteUnwinder(child.pid, **options).get_stack_trace()
        frames = [mine(t.frame_info) for i in result for t in i.threads]
        if all(f and f[0][0] in ('leaf', 'worker') for f in frames):
            return result
    return result
result = settled()
print(len(result), type(result[0]).__name__, result[0].interpreter_id, len(result[0].threads))
main = result[0].threads[0]
print(type(main).__name__, main.status & rd.THREAD_STATUS_MAIN_THREAD != 0, mine(main.frame_info))
print(all(type(f).__name__ == 'FrameInfo' and f.opcode is None for f in main.frame_info))
result = settled(all_threads=True)
for thread in result[0].threads:
    print(thread.status & rd.THREAD_STATUS_MAIN_THREAD != 0,
          thread.status & rd.THREAD_STATUS_HAS_GIL, mine(thread.frame_info))
print(rd.RemoteUnwinder(child.pid, only_active_thread=True).get_stack_trace())
statuses = rd.RemoteUnwinder(child.pid, all_threads=True, mode=1).get_stack_trace()
print([t.status & rd.THREAD_STATUS_ON_CPU for i in statuses for t in i.threads])
try:
    rd.RemoteUnwinder(child.pid, all_threads=True, only_active_thread=True)
except ValueError as e:
    print('ValueError', e)
child.stdin.write('done\n')
child.stdin.close()
print(child.wait(), child.stdout.read())
