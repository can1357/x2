# One loop over a Python context manager (`__exit__` packing its arguments): its trace
# inlines both methods.
class Managed:
    def __init__(self):
        self.depth = 0

    def __enter__(self):
        self.depth += 1
        return self

    def __exit__(self, *exc):
        self.depth -= 1


def run(n):
    m = Managed()
    total = 0
    for i in range(n):
        with m as inside:
            total += i + inside.depth
    return total


print(run(5000))
