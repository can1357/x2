# tier: 6
# features: weakref, gc, subprocess
# expect: stdout
# Weak-reference callbacks of objects that die in one collection run in creation order, never in
# address order: twelve child runs with different hash seeds print the same order.
import os, subprocess, sys

CHILD = r'''
import gc, weakref
order = []
class Node:
    pass
def build(count, tag):
    nodes = [Node() for _ in range(count)]
    for node in nodes:
        node.self_cycle = node
    refs = [weakref.ref(n, lambda r, i=i: order.append((tag, i))) for i, n in enumerate(nodes)]
    return nodes, refs
gc.collect()
nodes, refs = build(12, 'a')
padding = [Node() for _ in range(2000)]
del nodes
gc.collect()
print(order)
order.clear()
nodes, refs2 = build(8, 'b')
extra = [weakref.ref(nodes[3], lambda r, i=i: order.append(('extra', i))) for i in range(3)]
del nodes
gc.collect()
print(order)
'''

outputs = []
for seed in range(12):
    env = dict(os.environ, PYTHONHASHSEED=str(seed))
    done = subprocess.run([sys.executable, '-c', CHILD], env=env, capture_output=True, text=True)
    outputs.append(done.stdout + done.stderr)
print(outputs[0], end='')
print('identical in all runs:', len(set(outputs)) == 1)
