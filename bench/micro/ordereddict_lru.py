from collections import OrderedDict

N = 300000

def main():
    cache = OrderedDict()
    size = 100
    seed = 0
    hit = 0
    for i in range(N):
        seed = (1103515245 * seed + 12345) % 2147483648
        key = seed % 1000
        if key in cache:
            cache.move_to_end(key, last=True)
            hit += 1
        elif len(cache) == size:
            cache.popitem(last=False)
        cache[key] = i
    print(hit, len(cache), next(iter(cache)))

main()
