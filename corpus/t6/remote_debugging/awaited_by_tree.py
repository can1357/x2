# tier: 6
# features: remote_debugging, asyncio, subprocess
# expect: stdout
# get_all_awaited_by() of a child whose task tree waits in a TaskGroup: every task's
# coroutine stack (innermost first) and the tasks awaiting it; get_async_stack_trace() is
# empty while no task runs; `python -m asyncio pstree` draws the same tree.
import os, subprocess, sys, tempfile, _remote_debugging as rd
CHILD = '''import asyncio, sys
async def leaf(n):
    await asyncio.sleep(3600)
async def mid(n):
    async with asyncio.TaskGroup() as tg:
        tg.create_task(leaf(n), name=f"leaf-{n}")
        tg.create_task(leaf(n + 1))
        await asyncio.sleep(0)
        print("ready", flush=True)
async def main():
    await asyncio.create_task(mid(1), name="mid")
asyncio.run(main())
'''
path = os.path.join(tempfile.mkdtemp(), 'child.py')
with open(path, 'w') as f:
    f.write(CHILD)
child = subprocess.Popen([sys.executable, path], stdout=subprocess.PIPE, text=True)
print(child.stdout.readline().strip())
def stack(coro):
    return [f.funcname + (':%d' % f.location.lineno if f.filename == path else '')
            for f in coro.call_stack]
def tree():
    groups = rd.RemoteUnwinder(child.pid).get_all_awaited_by()
    names = {t.task_id: t.task_name for g in groups for t in g.awaited_by}
    rows = []
    for group in groups:
        for task in group.awaited_by:
            rows.append((task.task_name, [stack(c) for c in task.coroutine_stack],
                         [(names.get(c.task_name), stack(c)) for c in task.awaited_by]))
    return groups, rows
for _ in range(100000):
    groups, rows = tree()
    firsts = sorted(r[1][0][0] if r[1] and r[1][0] else '' for r in rows)
    if firsts == ['TaskGroup._aexit', 'main:11', 'sleep', 'sleep']:
        break
print(len(groups), groups[-1].thread_id, [len(g.awaited_by) for g in groups])
print(all(type(g).__name__ == 'AwaitedInfo' for g in groups))
for row in sorted(rows):
    print(*row)
print(rd.RemoteUnwinder(child.pid).get_async_stack_trace())
tree_text = subprocess.run([sys.executable, '-m', 'asyncio', 'pstree', str(child.pid)],
                           capture_output=True, text=True).stdout
for line in tree_text.splitlines():
    print(line.rsplit(' ', 1)[0] if '/' in line else line)
child.kill()
child.wait()
