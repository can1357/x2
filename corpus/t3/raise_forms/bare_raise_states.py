# tier: 3
# features: exceptions, raise
# expect: stdout
try:
    raise
except RuntimeError as error:
    print("RuntimeError:", error)

def reraiser():
    try:
        raise ValueError("inner")
    except ValueError:
        try:
            raise KeyError("nested")
        except KeyError:
            pass
        raise

try:
    reraiser()
except ValueError as error:
    print("reraised", repr(error))

def helper():
    raise
try:
    try:
        raise TypeError("outer")
    except TypeError:
        helper()
except TypeError as error:
    print("helper reraised", repr(error))
