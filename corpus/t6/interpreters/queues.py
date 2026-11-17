# tier: 6
# features: py315, interpreters
# expect: stdout
import _interpqueues as Q
import _interpreters as I


def attempt(label, func, *args):
    try:
        result = func(*args)
    except Exception as exc:
        print(label, '->', type(exc).__module__, type(exc).__name__, exc)
    else:
        print(label, '=>', result)


for cls in (Q.QueueError, Q.QueueNotFoundError):
    print(cls.__module__, cls.__qualname__, [base.__name__ for base in cls.__mro__[1:]], cls.__doc__)
print(sorted(name for name in dir(Q) if not name.startswith('__')))

base = len(Q.list_all())
q = Q.create(2)
r = Q.create(0, 1, 0)
print(q < r, len(Q.list_all()) - base)
print([entry[1:] for entry in Q.list_all() if entry[0] in (q, r)])
print(Q.get_maxsize(q), Q.get_count(q), Q.is_full(q), Q.get_queue_defaults(q), Q.get_queue_defaults(r))
attempt('get empty', Q.get, q)
Q.put(q, (1, 'a', b'b', None, 2.5))
Q.put(q, [1, {2: 3}])
print(Q.get_count(q), Q.is_full(q))
attempt('put full', Q.put, q, 3)
print(Q.get(q))
print(Q.get(q))
attempt('strict put', Q.put, r, [1])
Q.put(r, (1, 2))
print(Q.get(r))
attempt('bad unboundop', Q.put, q, 1, 9)
attempt('bad fallback', Q.put, q, 1, -1, 7)
attempt('create bad unboundop', Q.create, 1, 7)
attempt('create bad fallback', Q.create, 1, -1, 5)
attempt('unknown get', Q.get, 10 ** 6)
attempt('unknown count', Q.get_count, 10 ** 6)
attempt('negative id', Q.get, -1)
attempt('str id', Q.get, 'x')
attempt('huge id', Q.get, 2 ** 64)
attempt('release unbound', Q.release, q)
Q.bind(q)
Q.bind(q)
Q.release(q)
print(any(entry[0] == q for entry in Q.list_all()))
Q.release(q)
print(any(entry[0] == q for entry in Q.list_all()))
attempt('destroyed', Q.get_count, q)

