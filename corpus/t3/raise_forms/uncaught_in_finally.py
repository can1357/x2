# tier: 3
# features: exceptions, uncaught, finally
# expect: error: KeyError
try:
    print("try")
    raise ValueError("first")
finally:
    print("finally")
    raise KeyError("replaces")
