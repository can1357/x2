# tier: 3
# features: try_except
# expect: stdout
try:
    try: raise ValueError('x')
    except 42: print('wrong')
except TypeError as e: print(type(e).__name__, type(e.__context__).__name__)
