# tier: 7
# features: jit, loops, generators
# expect: stdout
# Generators, yield from and generator expressions consumed by hot loops.


def counting(n):
    for i in range(n):
        yield i * i % 97


def chained(n):
    yield from counting(n)
    yield from (j for j in range(n) if j % 5 == 0)


def pairs(n):
    a, b = 0, 1
    for _ in range(n):
        yield a, b
        a, b = b, (a + b) % 1000003


total = 0
for v in counting(3000):
    total += v
print(total)
print(sum(chained(2000)), max(chained(400)))
acc = 0
for a, b in pairs(2500):
    acc = (acc + a * 3 + b) % 1000003
print(acc)
print(sum(x * 2 for x in range(4000) if x & 1))
gen = counting(1000)
manual = 0
while True:
    try:
        manual += next(gen)
    except StopIteration:
        break
print(manual)


def accumulator():
    total = 0
    while True:
        value = yield total
        if value is None:
            return total
        total += value


g = accumulator()
next(g)
last = 0
for i in range(1500):
    last = g.send(i % 11)
print(last)
