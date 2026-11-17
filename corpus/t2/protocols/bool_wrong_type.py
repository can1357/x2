# tier: 2
# features: dunders, bool, errors
# expect: stdout
class Weird:
    def __init__(self, value):
        self.value = value
    def __bool__(self):
        return self.value

for value in [True, False, 1, 0, "yes", None]:
    try:
        if Weird(value):
            print(repr(value), "-> truthy")
        else:
            print(repr(value), "-> falsy")
    except TypeError as error:
        print(repr(value), "TypeError:", error)

class Sub(int):
    pass

try:
    bool(Weird(Sub(1)))
except TypeError as error:
    print("TypeError:", error)
