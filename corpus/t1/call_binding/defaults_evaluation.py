# tier: 1
# features: functions, defaults
# expect: stdout
counter = [0]
def make():
    counter[0] += 1
    return counter[0]

def f(a=make(), b=[]):
    b.append(a)
    return b

print(f(), f(), f(10), counter)
print(f.__defaults__)
f.__defaults__ = (5, [])
print(f())
f.__kwdefaults__ = {"x": 1}
def g(*, x=0):
    return x
g.__kwdefaults__ = {"x": 99}
print(g(), g(x=1))
del g.__kwdefaults__
try:
    g()
except TypeError as error:
    print("TypeError:", error)
