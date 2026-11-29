# RUN: --jit=on --baseline=off --jit-stress --thread-stress --jit-maxmcode=1 %s
# STDOUT: 0 2388060000
# STDOUT: 1 14388060000
# STDOUT: 2 26388060000
# STDOUT: 3 38388060000

# A machine-code cap forces flushes while four threads compile and run hot loops.
# Each workN returns N * sum(nonmultiples of 3) - sum(multiples of 3), over range(300).

import threading

SRC = '''
def work{n}(m):
    s = 0
    for i in range(m):
        if i % 3:
            s += i * {n}
        else:
            s -= i
    return s
'''

def make(n):
    ns = {}
    exec(SRC.format(n=n), ns)
    return ns['work%d' % n]

results = {}

def runner(k):
    total = 0
    for n in range(400):
        total += make(k * 1000 + n)(300)
    results[k] = total

threads = [threading.Thread(target=runner, args=(k,)) for k in range(4)]
for t in threads:
    t.start()
for t in threads:
    t.join()
for k in range(4):
    print(k, results[k])
