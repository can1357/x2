# tier: 4
# features: generators, throw
# expect: stdout
def worker():
    total = 0
    while True:
        try:
            value = yield total
            total += value
        except KeyError as error:
            print("recovered from", error)
            total = -1

w = worker()
next(w)
print(w.send(5), w.send(2))
print(w.throw(KeyError("k")))
print(w.send(10))
try:
    w.throw(ValueError("fatal"))
except ValueError as error:
    print("propagated", error)
print(next(w, "dead"))
try:
    w.throw(KeyError("late"))
except KeyError as error:
    print("throw into closed generator:", repr(error))
