# tier: 6
# features: generators, cpython_suite
# expect: stdout
# gen.throw(cls) normalizes like PyErr_NormalizeException: when instantiating cls fails
# (or returns no exception), that error is thrown into the generator (test_generators).
class E(Exception):
    def __new__(cls, *args, **kwargs):
        return cls
def boring():
    yield
g = boring()
try:
    g.throw(E)
except TypeError as e:
    print("fresh:", e)
print(next(g, "finished"))
def catching():
    try:
        yield
    except TypeError as e:
        print("inside:", e)
g = catching()
next(g)
try:
    g.throw(E)
except StopIteration:
    print("stopped")
class Bad(Exception):
    def __init__(self, *args):
        raise ValueError("no")
g = boring()
next(g)
try:
    g.throw(Bad)
except ValueError as e:
    print("ValueError", e)
