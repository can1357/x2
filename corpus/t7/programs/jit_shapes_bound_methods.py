# tier: 7
# features: jit, loops, methods
# expect: stdout
# Bound methods hoisted out of loops, and method calls on instances inside loops.


class Accumulator:
    def __init__(self):
        self.total = 0
        self.count = 0

    def add(self, value):
        self.total += value
        self.count += 1
        return self.total

    def mean(self):
        return self.total / self.count


items = []
append = items.append
for i in range(3000):
    append(i * 3 % 101)
print(len(items), sum(items))

acc = Accumulator()
add = acc.add
for v in items:
    add(v)
print(acc.total, acc.count, round(acc.mean(), 6))

other = Accumulator()
for i in range(2500):
    other.add(i % 7)
print(other.total, other.count)

words = []
push = words.append
upper = str.upper
for i in range(800):
    push(upper(f"w{i % 26}"))
print(len(words), words[:3], words[-1])

d = {}
setdefault = d.setdefault
for i in range(2000):
    setdefault(i % 50, []).append(i)
print(len(d), sum(len(v) for v in d.values()), d[7][:4])

pop = items.pop
popped = 0
while items:
    popped += pop()
print(popped)
