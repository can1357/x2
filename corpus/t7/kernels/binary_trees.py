# tier: 7
# features: kernel, classes, recursion
# expect: stdout
class Tree:
    def __init__(self, depth):
        if depth:
            self.left = Tree(depth - 1)
            self.right = Tree(depth - 1)
        else:
            self.left = self.right = None

    def check(self):
        if self.left is None:
            return 1
        return 1 + self.left.check() + self.right.check()


def main():
    depth = 5
    print('stretch', Tree(depth + 1).check())
    long_lived = Tree(depth)
    checksum = 0
    for d in range(4, depth + 1, 2):
        for _ in range(1 << (depth - d + 1)):
            checksum += Tree(d).check()
    print(checksum)
    print('long lived', long_lived.check())


main()
