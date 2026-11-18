# tier: 4
# features: generators, jit, str
# expect: stdout

import sys

seen = []

def render(x):
    if type(x) is list:
        return '[' + ','.join(render(item) for item in x) + ']'
    if type(x) is dict:
        return '{' + ','.join(visit(key) + ':' + render(item) for key, item in x.items()) + '}'
    return str(x)

def visit(key):
    seen.append(sys._getframe(1).f_code.co_name)
    return key

def mutate(value, rows):
    if value == 1:
        rows.append('new')
    seen.append(value)
    return value

def join(gen):
    return '|'.join(gen)

for i in range(120):
    result = render({'a': [i, [], ['x', True]], 'b': {'z': i}})
    plain = '/'.join(item for item in ['one', 'two'])
print(result, len(seen), seen[0], plain)

error = None
for i in range(12):
    rows = ['old', 1, 'tail']
    seen.clear()
    try:
        join(mutate(item, rows) for item in rows)
    except TypeError as exc:
        assert seen == ['old', 1, 'tail', 'new']
        error = str(exc)
print(error, seen)

def partial():
    yield 'skip'
    yield from ('a', 'b')
    try:
        join(gen)
    except ValueError:
        yield 'running'
    raise LookupError('at the end')


gen = partial()
print(next(gen))
try:
    print(join(gen))
except LookupError as exc:
    print(str(exc), next(gen, 'closed'))
