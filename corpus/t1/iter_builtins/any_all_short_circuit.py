# tier: 1
# features: builtins, any, all
# expect: stdout
def tracked(values):
    for v in values:
        print("produce", v)
        yield v
print(any(tracked([0, 0, 3, 4])))
print(all(tracked([1, 2, 0, 5])))
print(any([]), all([]), any(tracked([])), all(x for x in ()))
print(any(x > 2 for x in tracked(range(10))))
class Weird:
    def __bool__(self):
        raise RuntimeError("bool called")
try:
    any([Weird()])
except RuntimeError as error:
    print("RuntimeError:", error)
print(all([1, [], 2]), any([0, "", None, ()]))
