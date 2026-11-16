# tier: 3
# features: chaining
# expect: stdout
e = ValueError()
e.__notes__ = ['existing']
e.add_note('next')
print(e.__notes__)
e.__notes__ = ()
try: e.add_note('bad')
except TypeError as caught: print(type(caught).__name__)
