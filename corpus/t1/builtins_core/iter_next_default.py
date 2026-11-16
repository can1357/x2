# tier: 1
# features: builtins_core, iter
# expect: stdout
it = iter([None, 2])
print(next(it, 'end'), next(it, 'end'), next(it, 'end'))
try:
    next(it)
except StopIteration as e:
    print(type(e).__name__)
