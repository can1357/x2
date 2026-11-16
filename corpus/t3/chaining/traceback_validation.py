# tier: 3
# features: chaining
# expect: stdout
e = ValueError()
for value in (42, 'bad'):
    try: e.with_traceback(value)
    except TypeError as caught: print(type(caught).__name__)
try: e.__traceback__ = 42
except TypeError as caught: print(type(caught).__name__)
