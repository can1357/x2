# RUN: --jit=off --baseline=off %s
# RUN: --jit=on --baseline=off %s
# RUN: --jit=on --baseline=on %s
# RUN: --jit=on --baseline=on --jit-hotloop=3 %s
# STDOUT: jit_shape_cache.py.out

class Node:
    def __init__(self, key, value):
        self.key = key
        self.value = value
        self.prev = None
        self.next = None


class Chain:
    def __init__(self):
        self.head = None
        self.tail = None
        self.count = 0

    def push(self, node):
        if self.head is None:
            self.head = node
            node.prev = None
        elif self.tail:
            node.prev = self.tail
            self.tail.next = node
        self.tail = node
        node.next = None

    def unlink(self, node):
        if self.head == node:
            self.head = node.next
        if self.tail == node:
            self.tail = node.prev
        if node.prev:
            node.prev.next = node.next
        if node.next:
            node.next.prev = node.prev

    def touch(self, node):
        self.unlink(node)
        self.push(node)


class Cache:
    def __init__(self, size):
        self.size = size
        self.nodes = {}
        self.chain = Chain()

    def get(self, key):
        node = self.nodes.get(key, None)
        if node is None:
            return None
        self.chain.touch(node)
        return node.value

    def put(self, key, value):
        node = self.nodes.get(key, None)
        if node is not None:
            node.value = value
            self.chain.touch(node)
        elif self.chain.count == self.size:
            oldest = self.chain.head
            del self.nodes[oldest.key]
            oldest.key = key
            oldest.value = value
            self.chain.touch(oldest)
            self.nodes[key] = oldest
        else:
            node = Node(key, value)
            self.chain.push(node)
            self.chain.count += 1
            self.nodes[key] = node


def main():
    cache = Cache(50)
    first = 0
    second = 1
    hits = 0
    total = 0
    for i in range(8000):
        first = (first * 1103515245 + 12345) % 2147483648
        cache.put(first % 500, i)
        second = (second * 1103515245 + 12345) % 2147483648
        got = cache.get(second % 500)
        if got is not None:
            hits += 1
            total += got
    print(hits, total, len(cache.nodes), cache.chain.head.key, cache.chain.tail.key)


main()
