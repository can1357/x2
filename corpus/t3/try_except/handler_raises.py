# tier: 3
# features: try_except
# expect: stdout
try:
    try: raise ValueError('first')
    except ValueError: raise TypeError('second')
except TypeError as e:
    print(e.args, type(e.__context__).__name__)
