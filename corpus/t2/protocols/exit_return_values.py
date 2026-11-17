# tier: 2
# features: dunders, with
# expect: stdout
class Ctx:
    def __init__(self, result):
        self.result = result
    def __enter__(self):
        return self
    def __exit__(self, *args):
        return self.result

class Truthy:
    def __bool__(self):
        print("bool on exit result")
        return True

def run(result):
    try:
        with Ctx(result):
            1 / 0
        return "swallowed"
    except ZeroDivisionError:
        return "raised"

for result in [None, True, False, Truthy(), 2]:
    print(type(result).__name__, run(result))

def returns_in_with():
    with Ctx(True):
        return "returned"
print(returns_in_with())
