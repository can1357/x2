import sys

sys.path.insert(0, sys.argv[1])
import cy_gen as m

print(list(m.countdown(4)), list(m.delegate(3)))
g = m.countdown(2)
print(next(g), next(g))
try:
    next(g)
except StopIteration as e:
    print("StopIteration", e.value)
add5 = m.make_adder(5)
print(add5(1), add5.__name__, add5.__qualname__)
inc = m.make_counter()
print(inc(), inc(), inc(10))
print(m.comprehensions(range(7)))
print(m.sort_by(["ccc", "a", "bb", "aa"]))
e = m.echo()
print(next(e), e.send("x"), e.send("y"))
e.close()
co = m.gather([1, 2, 3])
print(type(co).__name__)
try:
    co.send(None)
except StopIteration as stop:
    print("gather", stop.value)
print(m.use_with())
print(type(m.countdown(1)).__name__, m.countdown.__name__)
