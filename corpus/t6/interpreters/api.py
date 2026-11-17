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


print(I.get_current(), I.get_main(), I.list_all(), I.list_all(require_ready=True))
print([(name, getattr(I, name)) for name in sorted(dir(I)) if name.startswith('WHENCE_')])
for cls in (I.InterpreterError, I.InterpreterNotFoundError, I.NotShareableError):
    print(cls.__module__, cls.__qualname__, [base.__name__ for base in cls.__mro__[1:]], cls.__doc__)
print(I.CrossInterpreterBufferView.__module__, I.CrossInterpreterBufferView.__doc__)
print(I.__doc__)

a = I.create()
b = I.create('legacy')
print(type(a).__name__, a < b, len(I.list_all()))
print([whence for _, whence in I.list_all()])
print(I.whence(0), I.whence(a), I.is_running(0), I.is_running(a))
print(I.get_config(0))
print(I.get_config(a))
print(I.get_config(b))
print(I.new_config())
print(I.new_config('legacy', gil='own'))
print(I.new_config('empty'))
print(I.new_config('default', allow_fork=True))

for interp in (a, b):
    I.destroy(interp)
print(I.list_all())
