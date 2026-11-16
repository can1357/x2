# tier: 1
# features: closures, nonlocal, lambda, scoping
# expect: stdout
def counter(start):
    count = start

    def bump(step=1):
        nonlocal count
        count += step
        return count
    return bump


c = counter(10)
print(c(), c(), c(5))
other = counter(0)
print(other(), c())

late = [lambda: i for i in range(3)]
early = [lambda i=i: i for i in range(3)]
print([f() for f in late], [f() for f in early])

x = "global"


def outer():
    x = "outer"

    def inner():
        return x
    x = "rebound"
    return inner


print(outer()(), x)


def make_adders():
    return [lambda n, k=k: n + k for k in range(3)]


print([add(10) for add in make_adders()])


def shadow():
    try:
        print(y)
    except UnboundLocalError as e:
        print("UnboundLocalError:", e)
    y = 1
    return y


print(shadow())
