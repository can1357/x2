# tier: 3
# features: try_except
# expect: stdout
try:
    try: print('body')
    except ValueError: print('wrong')
    else: raise ValueError('else')
except ValueError as e: print(e.args)
