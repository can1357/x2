# tier: 4
# features: generators, yield_from, errors
# expect: stdout
def g(x):
    yield from x

for value in [5, None, 1.5]:
    try:
        list(g(value))
    except TypeError as error:
        print("TypeError:", error)
class Weird:
    def __iter__(self):
        return self
    def __next__(self):
        raise StopIteration(42)
def capture():
    result = yield from Weird()
    print("captured", result)
    yield result
print(list(capture()))
