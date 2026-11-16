# tier: 7
# features: program, graph, recursion, exceptions, dict
# expect: stdout
class CycleError(Exception):
    pass

def schedule(graph):
    state, order, path = {}, [], []
    def visit(node):
        if state.get(node) == 'done':
            return
        if state.get(node) == 'active':
            start = path.index(node)
            raise CycleError(tuple(path[start:] + [node]))
        state[node] = 'active'
        path.append(node)
        for dependency in graph[node]:
            visit(dependency)
        path.pop()
        state[node] = 'done'
        order.append(node)
    for node in graph:
        visit(node)
    return order

graph = {'package': ['test', 'docs'], 'test': ['compile', 'lint'],
         'compile': ['parse'], 'parse': [], 'lint': ['parse'],
         'docs': ['parse'], 'unrelated': []}
order = schedule(graph)
print('order', order)
print('valid', all(order.index(dep) < order.index(node)
                   for node, deps in graph.items() for dep in deps))
values = {}
for node in order:
    values[node] = 1 + sum(values[dep] for dep in graph[node])
print('costs', list(values.items()))
for cyclic in ({'a': ['b'], 'b': ['c'], 'c': ['a']}, {'self': ['self']}):
    try:
        schedule(cyclic)
    except CycleError as error:
        print(type(error).__name__, error.args[0])
print('empty', schedule({}))
