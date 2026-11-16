a = lambda x=(lambda: 1): x()
b = lambda x: lambda y: x + y
c = lambda x, y=(one, two): x if x else y
d = lambda x, /, y=2, *, z=3: x + y + z
e = [lambda x=x: x for x in values]
