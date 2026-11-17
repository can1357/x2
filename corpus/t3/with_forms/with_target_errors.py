# tier: 3
# features: with, unpacking, errors
# expect: stdout
class Ctx:
    def __enter__(self):
        return (1, 2, 3)
    def __exit__(self, kind, value, tb):
        print("exit", kind.__name__ if kind else None)

with Ctx() as (a, b, c):
    print(a, b, c)
try:
    with Ctx() as (a, b):
        print("unreachable")
except ValueError as error:
    print("ValueError:", error)
target = {}
with Ctx() as target["k"]:
    pass
print(target)
with Ctx() as [first, *rest]:
    print(first, rest)
