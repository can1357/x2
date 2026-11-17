# tier: 2
# features: exceptions, str
# expect: stdout
class Pretty(Exception):
    def __str__(self):
        return f"<{len(self.args)} args>"
    def __repr__(self):
        return "Pretty!"

try:
    raise Pretty(1, 2)
except Pretty as error:
    print(error, repr(error), f"{error}", "%s" % error, [error])

class KeyLike(KeyError):
    pass
print(str(KeyLike("x")), str(KeyError("x")))

class Broken(Exception):
    def __str__(self):
        raise ValueError("str failed")
try:
    str(Broken())
except ValueError as error:
    print("ValueError:", error)
