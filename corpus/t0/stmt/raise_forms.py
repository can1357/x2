def f(error, cause):
    if error:
        raise error
    raise
def g():
    raise Factory("bad") from None
def h():
    raise Error from cause
