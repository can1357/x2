# tier: 6
# features: remote_debugging, gc, subprocess, interpreters
# expect: stdout
# get_gc_stats(pid) and GCMonitor(pid).get_gc_stats() of a child: GCStatsInfo records per
# generation (11, 3, 3 slots) whose newest running totals advance with each gc.collect(n),
# per interpreter with all_interpreters=True; argument errors.
import subprocess, sys, _remote_debugging as rd
CHILD = '''import gc, sys
interp = None
def churn():
    keep = [[] for _ in range(300)]
    for node in keep: node.append(node)
for line in sys.stdin:
    command = line.split()
    if command[0] == 'collect':
        churn()
        gc.collect(int(command[1]))
    elif command[0] == 'sub':
        import concurrent.interpreters as interpreters
        interp = interpreters.create()
        interp.exec('import gc\\nfor n in range(3): gc.collect(n)')
    print('done', flush=True)
if interp is not None:
    interp.close()
'''
child = subprocess.Popen([sys.executable, '-c', CHILD], stdin=subprocess.PIPE,
                         stdout=subprocess.PIPE, text=True)
def ask(command):
    child.stdin.write(command + '\n')
    child.stdin.flush()
    assert child.stdout.readline() == 'done\n'
def newest(stats, generation, iid=0):
    return max((s for s in stats if s.gen == generation and s.iid == iid), key=lambda s: s.ts_start)
for n in range(3):
    ask('collect %d' % n)
before = rd.get_gc_stats(child.pid)
print(type(before).__name__, type(before[0]).__name__, type(before[0]).__match_args__)
print([sum(1 for s in before if s.gen == g) for g in range(3)], sorted({s.iid for s in before}))
print([type(v).__name__ for v in before[0]])
monitor = rd.GCMonitor(child.pid)
for n in range(3):
    ask('collect %d' % n)
after = monitor.get_gc_stats()
for g in range(3):
    old, new = newest(before, g), newest(after, g)
    print(g, new.collections > old.collections, new.ts_start > old.ts_start,
          new.ts_stop >= new.ts_start, new.duration > old.duration,
          new.candidates > old.candidates, new.collected >= old.collected,
          new.uncollectable >= old.uncollectable)
ask('sub')
print(sorted({s.iid for s in monitor.get_gc_stats()}))
every = monitor.get_gc_stats(all_interpreters=True)
iids = sorted({s.iid for s in every})
print(len(iids) > 1, [sorted({s.gen for s in every if s.iid == i}) for i in iids])
print(all(newest(every, g, i).collections > 0 for g in range(3) for i in iids))
for call in (lambda: rd.get_gc_stats(), lambda: rd.get_gc_stats(child.pid, True),
             lambda: rd.GCMonitor(), lambda: rd.get_gc_stats('x')):
    try: call()
    except TypeError as e: print('TypeError', e)
child.stdin.close(), child.wait()
