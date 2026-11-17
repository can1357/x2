# tier: 6
# features: py315, interpreters
# expect: stdout
import _interpreters as I


def attempt(label, func, *args, **kwargs):
    try:
        result = func(*args, **kwargs)
    except Exception as exc:
        print(label, '->', type(exc).__name__, exc)
    else:
        print(label, '=>', result)


a = I.create()
b = I.create('legacy')
for _ in range(2):
    try:
        I.create('empty')
    except I.InterpreterError:
        pass
c = I.create(reqrefs=True)
print(any(id == c for id, _ in I.list_all()))
I.incref(c)
I.decref(c)
print(any(id == c for id, _ in I.list_all()))
attempt('decref again', I.decref, c)
d = I.create()
I.decref(d)
print(any(id == d for id, _ in I.list_all()))
for interp in (a, b, d):
    I.destroy(interp)
print(I.list_all())
attempt('destroy twice', I.destroy, a)
attempt('exec destroyed', I.exec, a, 'pass')
