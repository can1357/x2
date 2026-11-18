from itertools import repeat
import multiprocessing
from multiprocessing.queues import SimpleQueue

N = 80

def scale(u, i):
    return u[i] * 0.5

def main():
    n = 2000
    size = 125
    ctx = multiprocessing.get_context()
    tasks = SimpleQueue(ctx=ctx)
    results = SimpleQueue(ctx=ctx)
    u = [1.0 / (k + 1) for k in range(n)]
    total = 0.0
    for job in range(N):
        args = zip(repeat(u), range(n))
        for c in range(n // size):
            tasks.put((job, c, scale, tuple(next(args) for _ in range(size))))
            job_id, c_id, func, chunk = tasks.get()
            results.put((job_id, c_id, (True, [func(*a) for a in chunk])))
            _, _, (ok, values) = results.get()
            total += values[-1]
    print(f"{total:.6f}")

main()
