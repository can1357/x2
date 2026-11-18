import sys
import threading

sys.path.insert(0, sys.argv[1])
import t_ft_locks as m

print("gil enabled", sys._is_gil_enabled())
print("functions", m.section_functions([1]))

threads = [threading.Thread(target=m.mutex_add, args=(300,)) for _ in range(4)]
for t in threads:
    t.start()
for t in threads:
    t.join()
print("mutex", m.mutex_state())

items = []
threads = [threading.Thread(target=m.section_append, args=(items, tag, 500)) for tag in range(4)]
for t in threads:
    t.start()
for t in threads:
    t.join()
print("append", len(items), sorted(items) == sorted(t * 1000 + i for t in range(4) for i in range(500)))
runs = 0
previous = None
for value in items:
    if previous is None or value // 1000 != previous // 1000 or value != previous + 1:
        runs += 1
    previous = value
print("unbroken sections", runs == 4)

a, b = ["a", 1], ["b", 2]
print("swap", m.section_swap(a, b), a, b, m.section_swap([], b))
try:
    m.section_swap(a, ())
except TypeError as error:
    print("swap error", error)
