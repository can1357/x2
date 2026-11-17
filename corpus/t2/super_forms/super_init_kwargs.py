# tier: 2
# features: super, init, keywords
# expect: stdout
class Shape:
    def __init__(self, *, name="shape", **rest):
        print("Shape", name, sorted(rest))
        super().__init__(**rest)

class Colored:
    def __init__(self, *, color="none", **rest):
        print("Colored", color, sorted(rest))
        super().__init__(**rest)

class Square(Shape, Colored):
    def __init__(self, side, **rest):
        print("Square", side)
        super().__init__(**rest)

Square(3, name="sq", color="red")
try:
    Square(1, extra=1)
except TypeError as error:
    print("TypeError:", error)
