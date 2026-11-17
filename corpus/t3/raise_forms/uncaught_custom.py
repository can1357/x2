# tier: 3
# features: exceptions, uncaught
# expect: error: Custom
class Custom(Exception):
    pass

def deep(n):
    if n == 0:
        raise Custom("from depth")
    deep(n - 1)

print("before")
deep(3)
