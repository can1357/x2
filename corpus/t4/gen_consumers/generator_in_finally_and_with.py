# tier: 4
# features: generators, finally, with
# expect: stdout
import contextlib
@contextlib.contextmanager
def scope(name):
    print("enter", name)
    try:
        yield
    finally:
        print("exit", name)

def gen():
    with scope("gen"):
        for i in range(3):
            try:
                yield i
            finally:
                print("after yield", i)

g = gen()
print(next(g), next(g))
g.close()
print(list(gen()))
def early_return():
    try:
        yield 1
        return
    finally:
        print("early finally")
print(list(early_return()))
