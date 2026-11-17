# tier: 2
# features: super, new
# expect: stdout
class Counted:
    count = 0
    def __new__(cls, *args):
        Counted.count += 1
        obj = super().__new__(cls)
        obj.args = args
        return obj

class Point(Counted):
    def __new__(cls, x, y):
        obj = super().__new__(cls, x, y)
        obj.sum = x + y
        return obj
    def __init__(self, x, y):
        self.x = x

p = Point(1, 2)
print(p.args, p.sum, p.x, Counted.count)
try:
    object.__new__(Point, 1)
    print("object.__new__ accepted args")
except TypeError as error:
    print("TypeError:", error)
