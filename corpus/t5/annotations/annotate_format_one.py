# tier: 5
# features: annotations, pep649, pep749
# expect: stdout
def f(x: int) -> str: pass
print(callable(f.__annotate__))
print(f.__annotate__(1))
print(f.__annotate__(1))
