# tier: 7
# features: programs, dunders, dicts, classes
# expect: stdout
"""An LRU cache with a doubly linked list, mapping dunders and statistics."""


class Node:
    __slots__ = ("key", "value", "prev", "next")

    def __init__(self, key=None, value=None):
        self.key = key
        self.value = value
        self.prev = self.next = None


class LRUCache:
    def __init__(self, capacity):
        if capacity <= 0:
            raise ValueError("capacity must be positive")
        self.capacity = capacity
        self.map = {}
        self.head = Node()
        self.tail = Node()
        self.head.next = self.tail
        self.tail.prev = self.head
        self.hits = self.misses = self.evictions = 0

    def _unlink(self, node):
        node.prev.next = node.next
        node.next.prev = node.prev

    def _push_front(self, node):
        node.next = self.head.next
        node.prev = self.head
        self.head.next.prev = node
        self.head.next = node

    def __getitem__(self, key):
        node = self.map.get(key)
        if node is None:
            self.misses += 1
            raise KeyError(key)
        self.hits += 1
        self._unlink(node)
        self._push_front(node)
        return node.value

    def __setitem__(self, key, value):
        node = self.map.get(key)
        if node is not None:
            node.value = value
            self._unlink(node)
            self._push_front(node)
            return
        if len(self.map) >= self.capacity:
            oldest = self.tail.prev
            self._unlink(oldest)
            del self.map[oldest.key]
            self.evictions += 1
        node = Node(key, value)
        self.map[key] = node
        self._push_front(node)

    def __delitem__(self, key):
        node = self.map.pop(key)
        self._unlink(node)

    def __contains__(self, key):
        return key in self.map

    def __len__(self):
        return len(self.map)

    def __iter__(self):
        node = self.head.next
        while node is not self.tail:
            yield node.key
            node = node.next

    def get(self, key, default=None):
        try:
            return self[key]
        except KeyError:
            return default

    def __repr__(self):
        items = ", ".join(f"{k!r}: {self.map[k].value!r}" for k in self)
        return f"LRUCache({self.capacity}, {{{items}}})"


cache = LRUCache(3)
for i, word in enumerate(["a", "b", "c", "a", "d", "b", "e"]):
    if word in cache:
        print("hit", word, cache[word])
    else:
        cache[word] = i
        print("store", word, list(cache))
print(repr(cache), len(cache))
print(cache.get("a"), cache.get("missing", "dflt"))
del cache["e"]
print(list(cache), "e" in cache)
try:
    del cache["e"]
except KeyError as error:
    print("KeyError:", error)
try:
    LRUCache(0)
except ValueError as error:
    print("ValueError:", error)
print("hits", cache.hits, "misses", cache.misses, "evictions", cache.evictions)

def memoize(capacity):
    def decorator(fn):
        store = LRUCache(capacity)
        def wrapper(n):
            if n in store:
                return store[n]
            result = fn(n)
            store[n] = result
            return result
        wrapper.store = store
        return wrapper
    return decorator

@memoize(50)
def fib(n):
    return n if n < 2 else fib(n - 1) + fib(n - 2)

print(fib(80), len(fib.store), fib.store.evictions)
