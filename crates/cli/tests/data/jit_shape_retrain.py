# RUN: --jit=off --baseline=off %s
# RUN: --jit=on --baseline=off %s
# RUN: --jit=on --baseline=on %s
# RUN: --jit=on --baseline=on --jit-hotloop=3 %s
# STDOUT: jit_shape_retrain.py.out

class Table:
    def __init__(self):
        self.slots = {}
        self.hits = 0

    def put(self, key, value):
        old = self.slots.get(key, None)
        if old is not None:
            self.hits += 1
            return
        self.slots[key] = value

    def has(self, key):
        return self.slots.get(key, None) is not None


def main():
    table = Table()
    seed = 1
    found = 0
    for i in range(1, 12001):
        seed = (seed * 1103515245 + 12345) % 2147483648
        # The first passes fill the table (every lookup misses), the rest update it.
        table.put(seed % 4000 if i < 400 else seed % 40, i)
        if table.has((seed >> 5) % 4000):
            found += 1
    print(found, table.hits, len(table.slots))


main()
