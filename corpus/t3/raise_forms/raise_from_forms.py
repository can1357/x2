# tier: 3
# features: exceptions, chaining, raise
# expect: stdout
def show(error):
    print(type(error).__name__, error, "cause:", repr(error.__cause__),
          "context:", repr(error.__context__), "suppress:", error.__suppress_context__)

for cause in [None, ValueError("v"), ValueError]:
    try:
        try:
            raise KeyError("first")
        except KeyError:
            raise RuntimeError("second") from cause
    except RuntimeError as error:
        show(error)
try:
    raise RuntimeError("bare") from None
except RuntimeError as error:
    show(error)
