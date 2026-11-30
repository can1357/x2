"""Threads and concurrency: locks, events, conditions, thread-locals, queues, threads, socketpair, asyncio.

Library kernels of docs/roadmap/stdlib-in-rust.md (P0, "Library rows in the micro table"):
one loop per library operation, each run once at the size in KERNELS (about 8 ms under
CPython 3.13, at most about 20 ms under x2 when the plan measured it). Each returns a value
of the operation it times; the row prints a checksum of those values.
"""

import asyncio
import queue
import socket
import threading

_lock = threading.Lock(); _rlock = threading.RLock()


def threading_lock_with(n):
    for i in range(n):
        with _lock: pass
    return _lock.locked()


def threading_rlock_with(n):
    for i in range(n):
        with _rlock: pass
    return n


def threading_event_condition(n):
    e = threading.Event(); c = threading.Condition()
    for i in range(n // 4):
        e.set(); e.is_set(); e.clear()
        with c: c.notify()
    return e.is_set()


def threading_current_local(n):
    loc = threading.local(); loc.x = 1; ct = threading.current_thread
    for i in range(n // 2): ct(); loc.x
    return loc.x, ct() is threading.main_thread()


def queue_put_get(n):
    q = queue.Queue(); p = q.put; g = q.get
    for i in range(n // 4): p(i); g()
    return q.qsize()


def simplequeue_put_get(n):
    q = queue.SimpleQueue(); p = q.put; g = q.get
    for i in range(n): p(i); g()
    return q.empty()


def thread_start_join(n):
    for i in range(n // 2000):
        t = threading.Thread(target=int); t.start(); t.join()
    return t.is_alive()


def socketpair_send_recv(n):
    a, b = socket.socketpair()
    for i in range(n // 50): a.send(b'x' * 64); b.recv(64)
    a.close(); b.close()
    return n


def asyncio_run_sleep0(n):
    async def main(m):
        for i in range(m): await asyncio.sleep(0)
    asyncio.run(main(n // 50))
    return n


def asyncio_gather_tasks(n):
    async def one(i): return i
    async def main(m):
        for i in range(m // 10): await asyncio.gather(*[one(j) for j in range(10)])
    asyncio.run(main(n // 50))
    return n


KERNELS = (
    (threading_lock_with, 120_000),
    (threading_rlock_with, 100_000),
    (threading_event_condition, 52_000),
    (threading_current_local, 290_000),
    (queue_put_get, 52_000),
    (simplequeue_put_get, 340_000),
    (thread_start_join, 560_000),
    (socketpair_send_recv, 680_000),
    (asyncio_run_sleep0, 30_000),
    (asyncio_gather_tasks, 68_000),
)


def main():
    results = [kernel(n) for kernel, n in KERNELS]
    checksum = 0
    for char in repr(results):
        checksum = (checksum * 31 + ord(char)) % 1_000_000_007
    print(len(results), checksum)


main()
