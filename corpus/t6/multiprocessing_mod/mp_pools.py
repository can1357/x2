# tier: 6
# features: multiprocessing, concurrent.futures, threading
# expect: stdout
# Pools and queues whose helper threads (feeder, result handler, executor manager) run beside
# the main thread, under every start method.
import concurrent.futures as cf
import multiprocessing as mp


def square(x):
    return x * x


def fail(x):
    raise ValueError(f"bad {x}")


def produce(queue, count):
    for i in range(count):
        queue.put(("item", i))
    queue.put(None)


def run(method):
    ctx = mp.get_context(method)
    with cf.ProcessPoolExecutor(max_workers=2, mp_context=ctx) as ex:
        print(method, "executor map", list(ex.map(square, range(8), chunksize=3)))
        futures = [ex.submit(square, i) for i in range(5)]
        print(method, "as_completed", sorted(f.result() for f in cf.as_completed(futures)))
        error = ex.submit(fail, 3).exception()
        print(method, "exception", type(error).__name__, error)
    with ctx.Pool(2) as pool:
        print(method, "pool map", pool.map(square, range(6)))
        print(method, "pool async", pool.apply_async(square, (7,)).get(timeout=60))
        print(method, "pool imap", list(pool.imap_unordered(square, range(4))) and "ok")
    queue = ctx.Queue()
    worker = ctx.Process(target=produce, args=(queue, 50))
    worker.start()
    items = []
    while (item := queue.get(timeout=60)) is not None:
        items.append(item[1])
    worker.join()
    print(method, "queue", len(items), sum(items), worker.exitcode)
    simple = ctx.SimpleQueue()
    simple.put([1, 2, 3])
    print(method, "simple queue", simple.get(), simple.empty())


if __name__ == "__main__":
    for method in ("fork", "forkserver", "spawn"):
        run(method)
