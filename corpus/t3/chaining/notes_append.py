# tier: 3
# features: chaining
# expect: stdout
e = ValueError('x')
print(hasattr(e, '__notes__'))
e.add_note('first')
e.add_note('astral: 🌍')
print(e.__notes__, e.args, str(e))
