# tier: 7
# features: jit, loops, closures
# expect: stdout
# Closures, nonlocal counters and lambdas called from hot loops.


def make_counter(step):
    total = 0

    def bump(n):
        nonlocal total
        total += n * step
        return total

    return bump


counter = make_counter(3)
for i in range(2000):
    counter(i % 17)
print(counter(0))


def compose(f, g):
    return lambda x: f(g(x))


inc = lambda x: x + 1
dbl = lambda x: x * 2
pipeline = compose(inc, compose(dbl, inc))
print(sum(pipeline(i) for i in range(3000)))

adders = [lambda x, k=k: x + k for k in range(10)]
acc = 0
for i in range(1500):
    acc += adders[i % 10](i)
print(acc)


def outer(limit):
    seen = []

    def record(v):
        seen.append(v)
        return len(seen)

    total = 0
    for i in range(limit):
        if i % 3 == 0:
            total += record(i)
    return total, seen[-1], len(seen)


print(outer(3000))


def memo():
    cache = {}

    def fib(n):
        if n < 2:
            return n
        if n not in cache:
            cache[n] = fib(n - 1) + fib(n - 2)
        return cache[n]

    return fib


fib = memo()
print([fib(n) % 1000003 for n in range(0, 600, 60)])
