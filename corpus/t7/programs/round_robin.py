# tier: 7
# features: program, generators, coroutines, exceptions, finally
# expect: stdout
log = []

class Cancelled(Exception):
    pass

def worker(name, steps):
    total = 0
    try:
        for step in range(steps):
            try:
                value = yield name, step, total
                total += value
            except Cancelled:
                log.append((name, 'cancelled'))
                return -1
        return total
    finally:
        log.append((name, 'closed'))

pending = [('A', worker('A', 3)), ('B', worker('B', 2)), ('C', worker('C', 0))]
ready = []
for name, task in pending:
    try:
        print('prime', next(task))
        ready.append((name, task))
    except StopIteration as done:
        print('done', name, done.value)
turn = 0
while ready:
    name, task = ready.pop(0)
    turn += 1
    try:
        if name == 'B' and turn > 2:
            yielded = task.throw(Cancelled())
        else:
            yielded = task.send(turn)
        print('yield', yielded)
        ready.append((name, task))
    except StopIteration as done:
        print('done', name, done.value)
print('log', log)
task = worker('D', 2)
print('close prime', next(task))
task.close()
print('close log', log)
try:
    worker('E', 1).send(3)
except TypeError as error:
    print('unprimed', type(error).__name__)
