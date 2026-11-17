# tier: 2
# features: exceptions, errors
# expect: stdout
for target in [object(), 5, "str", Exception, ValueError("v"), type("Fake", (), {})]:
    try:
        raise target
    except TypeError as error:
        print("TypeError:", error)
    except Exception as error:
        print("raised", type(error).__name__, error)
class Abstractish(Exception):
    def __init__(self):
        raise RuntimeError("cannot construct")
try:
    raise Abstractish
except RuntimeError as error:
    print("RuntimeError:", error)
try:
    raise ValueError from 5
except TypeError as error:
    print("TypeError:", error)
