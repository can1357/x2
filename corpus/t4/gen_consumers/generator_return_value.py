# tier: 4
# features: generators, return
# expect: stdout
def g():
    yield 1
    return "result"

def consumer():
    value = yield from g()
    print("got", value)
    return value * 2

c = consumer()
print(next(c))
try:
    next(c)
except StopIteration as stop:
    print("StopIteration value:", stop.value, stop.args)
print(list(consumer()))
def bad():
    yield 1
    raise StopIteration("inside")
try:
    list(bad())
except RuntimeError as error:
    print("RuntimeError:", error, "| cause:", repr(error.__cause__))
