# tier: 7
# features: jit, loops, polymorphism
# expect: stdout
# Polymorphic loop bodies: the same operation over values whose types change during the
# loop (guards fail and side exits are taken).
values = []
for i in range(3000):
    values.append(i if i % 3 == 0 else float(i) if i % 3 == 1 else str(i))
num = 0.0
texts = 0
for v in values:
    if isinstance(v, str):
        texts += len(v)
    else:
        num += v * 2
print(num, texts)


class A:
    def f(self):
        return 1


class B:
    def f(self):
        return 2


class C(A):
    def f(self):
        return super().f() + 10


objs = [A(), B(), C()]
total = 0
for i in range(3000):
    total += objs[i % 3].f() if i < 2000 else objs[0].f()
print(total)

shapes = 0
for i in range(2400):
    item = (i, str(i)) if i < 1200 else [i, str(i)]
    shapes += item[0] + len(item[1])
print(shapes)
late = 0
for i in range(1000):
    x = i if i < 900 else i + 0.5
    late += x
print(late)
