# tier: 7
# features: program, classes, generators, recursion, iteration
# expect: stdout
class Node:
    def __init__(self, key):
        self.key = key
        self.count = 1
        self.left = self.right = None

    def insert(self, key):
        if key == self.key:
            self.count += 1
            return
        side = 'left' if key < self.key else 'right'
        child = getattr(self, side)
        if child is None:
            setattr(self, side, Node(key))
        else:
            child.insert(key)

    def __iter__(self):
        if self.left is not None:
            yield from self.left
        for _ in range(self.count):
            yield self.key
        if self.right is not None:
            yield from self.right

    def __contains__(self, key):
        if key == self.key:
            return True
        child = self.left if key < self.key else self.right
        return child is not None and key in child

    def range(self, low, high):
        if self.left is not None and low < self.key:
            yield from self.left.range(low, high)
        if low <= self.key <= high:
            yield from (self.key for _ in range(self.count))
        if self.right is not None and self.key < high:
            yield from self.right.range(low, high)

tree = Node(5)
for value in (2, 8, 5, 1, 3, 7, 9, -2, 2**80):
    tree.insert(value)
print(list(tree))
print('membership', [(n, n in tree) for n in (5, 6, -2, 2**80)])
print('range', list(tree.range(2, 7)), list(tree.range(5, 5)), list(tree.range(9, 1)))
a, b = iter(tree), iter(tree)
print('interleave', next(a), next(a), next(b), list(b))
print('remaining', list(a))
