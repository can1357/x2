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


# items put by an interpreter that is destroyed before they are read
s = Q.create(0)
interp = I.create()
I.set___main___attrs(interp, {'qid': s})
I.exec(interp, '''
import _interpqueues as Q
Q.put(qid, 'replace', 3)
Q.put(qid, 'remove', 1)
Q.put(qid, 'error', 2)
Q.put(qid, ('kept',), 3)
''')
print(Q.get_count(s))
I.destroy(interp)
print(Q.get_count(s))
print(Q.get(s), Q.get(s), Q.get(s))
attempt('drained', Q.get, s)
Q.destroy(s)
attempt('destroy twice', Q.destroy, s)

# objects crossing through a queue
t = Q.create(0)
other = I.create()
I.exec(other, f'''
import _interpqueues as Q
Q.put({t}, 2 ** 70)
Q.put({t}, {{'k': [1, 2]}})
Q.put({t}, -2 ** 63)
''')
print(Q.get(t), Q.get(t), Q.get(t))
I.destroy(other)
Q.destroy(t)
