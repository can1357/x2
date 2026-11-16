# tier: 3
# features: try_except
# expect: stdout
try:
    raise IndexError('x')
except LookupError:
    print('base first')
except IndexError:
    print('wrong')
