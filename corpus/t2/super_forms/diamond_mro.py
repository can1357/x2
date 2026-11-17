# tier: 2
# features: super, mro, inheritance
# expect: stdout
class Root:
    def __init__(self):
        print("Root")

class Left(Root):
    def __init__(self):
        print("Left in")
        super().__init__()
        print("Left out")

class Right(Root):
    def __init__(self):
        print("Right in")
        super().__init__()
        print("Right out")

class Bottom(Left, Right):
    def __init__(self):
        print("Bottom in")
        super().__init__()
        print("Bottom out")

Bottom()
print([k.__name__ for k in Bottom.__mro__])
print(super(Left, Bottom()).__init__.__qualname__)
