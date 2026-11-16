# tier: 1
# features: truthiness, len
# expect: stdout
class Bad:
    def __len__(self):
        return -1
try:
    bool(Bad())
except ValueError as e:
    print(type(e).__name__)
