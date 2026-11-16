# tier: 1
# features: truthiness, bool
# expect: stdout
class Bad:
    def __bool__(self):
        return 1
try:
    bool(Bad())
except TypeError as e:
    print(type(e).__name__)
