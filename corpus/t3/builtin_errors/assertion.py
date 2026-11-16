# tier: 3
# features: builtin_errors
# expect: stdout
try: assert False, ('detail', 42)
except AssertionError as e: print(type(e).__name__, e.args)
assert True
print('after')
