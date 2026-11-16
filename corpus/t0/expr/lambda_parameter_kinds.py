a = lambda: value
b = lambda x, /, y=1, *args, z, flag=True, **kwargs: (x, y, args, z, kwargs)
c = lambda x, /: x
d = lambda *, key=1: key
e = lambda *args, **kwargs: args
