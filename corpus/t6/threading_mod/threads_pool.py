# tier: 6
# features: concurrent.futures, threading
# expect: stdout
# ThreadPoolExecutor: map, submit, as_completed, exceptions, shutdown.
import concurrent.futures as cf


def square(x):
    return x * x


with cf.ThreadPoolExecutor(max_workers=4) as ex:
    print(list(ex.map(square, range(10))))
    futures = [ex.submit(pow, 2, i) for i in range(8)]
    print(sorted(f.result() for f in cf.as_completed(futures)))
    f = ex.submit(lambda: 1 / 0)
    print(type(f.exception()).__name__)
    print(ex.submit(sum, [1, 2, 3]).result())
print("shutdown")
with cf.ThreadPoolExecutor(max_workers=2) as ex:
    results = list(ex.map(lambda pair: pair[0] + pair[1], [(i, i) for i in range(20)]))
print(results[-3:], sum(results))
