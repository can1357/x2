# tier: 1
# features: slicing, lists, jit
# expect: stdout
# Reversed slices with steps, read and assigned in hot loops, and a long-lived list whose
# prefix of fresh objects is reversed in place while enough garbage is made to collect.


class Box:
    def __init__(self, v):
        self.v = v


work = list(range(12))
for rep in range(500):
    work[1:9:2] = work[1:9:2][::-1]
    work[::-3] = work[::-3][::-1]
    if rep % 7 == 0:
        work[2:10] = work[9:1:-1]
print(work)
print(work[::-1], work[10:2:-2], work[-1:-13:-5], work[3:3:-1])

old = [Box(i) for i in range(20)]
garbage = 0
for rep in range(3000):
    k = rep % 19 + 2
    old[rep % 3] = Box(rep)
    old[:k] = old[:k][::-1]
    garbage += len([Box(j) for j in range(20)])
print([b.v for b in old], garbage)
