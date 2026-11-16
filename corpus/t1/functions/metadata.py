# tier: 1
# features: functions, attributes
# expect: stdout
def sample(a, b=2, *, c=3):
    "A short doc."
    return a + b + c
print(sample.__name__)
print(sample.__defaults__)
print(sample.__kwdefaults__)
print(sample.__doc__)
def bare():
    pass
print(bare.__defaults__, bare.__kwdefaults__, bare.__doc__)
