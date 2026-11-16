# tier: 1
# features: scoping, comprehension
# expect: stdout
x = 'outer'
print([x * 2 for x in range(3)])
print(x)
try:
    print(unseen)
except NameError as e:
    print(type(e).__name__)
print([unseen for unseen in []])
