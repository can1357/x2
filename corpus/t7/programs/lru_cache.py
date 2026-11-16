# tier: 7
# features: program, classes, dict, iteration
# expect: stdout
class LRU:
    def __init__(self, capacity):
        self.capacity = capacity
        self.data = {}
        self.hits = self.misses = 0

    def get(self, key, default=None):
        try:
            value = self.data.pop(key)
        except KeyError:
            self.misses += 1
            return default
        self.hits += 1
        self.data[key] = value
        return value

    def put(self, key, value):
        self.data.pop(key, None)
        self.data[key] = value
        evicted = None
        if len(self.data) > self.capacity:
            oldest = next(iter(self.data))
            evicted = (oldest, self.data.pop(oldest))
        return evicted

cache = LRU(2)
for key, value in [('a', 1), ('b', None), ('a', 3)]:
    print('put', key, cache.put(key, value), list(cache.data.items()))
print('get', cache.get('b'), list(cache.data.items()))
print('evict', cache.put('c', 4), list(cache.data.items()))
print('missing', cache.get('a', 'absent'))
print('get', cache.get('b', 'absent'))
print('stats', cache.hits, cache.misses)
for size in (0, 1):
    cache = LRU(size)
    print(size, cache.put('x', False), cache.put('y', 0), list(cache.data.items()))
