# tier: 3
# features: chaining
# expect: stdout
e = ValueError()
for value in (None, 1, ['x']):
    try: e.add_note(value)
    except TypeError as caught: print(type(caught).__name__)
print(hasattr(e, '__notes__'))
