# tier: 3
# features: exceptions, uncaught, traceback
# expect: error: ZeroDivisionError
def ratio(a, b):
    return a / b


print("before", ratio(1, 2))
try:
    ratio(1, 0)
except ZeroDivisionError:
    print("caught once")
print("about to fail")
ratio(3, 0)
print("never printed")
