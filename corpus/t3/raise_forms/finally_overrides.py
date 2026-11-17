# tier: 3
# features: exceptions, finally
# expect: stdout
def swallow():
    try:
        raise ValueError("lost")
    finally:
        return "finally wins"

def replace():
    try:
        raise ValueError("first")
    finally:
        raise KeyError("second")

def break_out():
    for _ in range(1):
        try:
            raise ValueError("dropped")
        finally:
            break
    return "after break"

print(swallow(), break_out())
try:
    replace()
except KeyError as error:
    print(repr(error), repr(error.__context__))
