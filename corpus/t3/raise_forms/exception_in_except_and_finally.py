# tier: 3
# features: exceptions, finally, context
# expect: stdout
def f():
    try:
        raise ValueError("a")
    except ValueError:
        raise KeyError("b")
    finally:
        print("finally runs")

try:
    f()
except KeyError as error:
    print(repr(error), repr(error.__context__))

def g():
    try:
        return "try"
    finally:
        print("cleanup")

def h():
    for i in range(3):
        try:
            continue
        finally:
            print("finally", i)
    return "loop done"
print(g(), h())
