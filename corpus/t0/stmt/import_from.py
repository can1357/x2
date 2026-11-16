from alpha import beta
from alpha.beta import gamma as g, delta
def f():
    from package import member as local
    return local
