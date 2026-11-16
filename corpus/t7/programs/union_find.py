# tier: 7
# features: program, classes, dict, graph
# expect: stdout
class UnionFind:
    def __init__(self, items):
        self.parent = {item: item for item in items}
        self.size = {item: 1 for item in self.parent}
        self.components = len(self.parent)

    def find(self, item):
        parent = self.parent[item]
        if parent != item:
            self.parent[item] = self.find(parent)
        return self.parent[item]

    def union(self, a, b):
        a, b = self.find(a), self.find(b)
        if a == b:
            return False
        if self.size[a] < self.size[b]:
            a, b = b, a
        self.parent[b] = a
        self.size[a] += self.size[b]
        self.components -= 1
        return True

    def groups(self):
        groups = {}
        for item in self.parent:
            groups.setdefault(self.find(item), []).append(item)
        return sorted(sorted(group) for group in groups.values())

uf = UnionFind('abcdefg')
for a, b in [('a', 'b'), ('c', 'd'), ('a', 'c'), ('b', 'd'), ('f', 'g'), ('g', 'a')]:
    print(a, b, uf.union(a, b), uf.components, uf.groups())
print('compressed', [(x, uf.find(x)) for x in 'abcdefg'])
print('sizes', [(x, uf.size[x]) for x in uf.parent if uf.find(x) == x])
try:
    uf.find('z')
except KeyError as error:
    print(type(error).__name__)
print('empty', UnionFind('').groups())
