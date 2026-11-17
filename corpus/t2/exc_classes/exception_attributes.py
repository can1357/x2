# tier: 2
# features: exceptions, attributes
# expect: stdout
class E(Exception):
    pass
e = E("x")
e.custom = 1
print(e.custom, e.__dict__)
print(e.__traceback__, e.__cause__, e.__context__, e.__suppress_context__)
e.__cause__ = ValueError("c")
print(e.__suppress_context__, repr(e.__cause__))
try:
    e.__cause__ = 5
except TypeError as error:
    print("TypeError:", error)
try:
    e.args = 7
except TypeError as error:
    print("TypeError:", error)
e.args = [1, 2]
print(e.args, str(e))
e.add_note("note 1")
print(e.__notes__)
try:
    e.add_note(5)
except TypeError as error:
    print("TypeError:", error)
