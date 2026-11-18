# tier: 6
# features: sqlite3, threading
# expect: stdout
# Callbacks of SQLite calls that run without the GIL take it back: functions from four
# threads at once, a raising function, aggregates, collations, trace and progress handlers.
import sqlite3
import threading


class Sum:
    def __init__(self):
        self.n = 0

    def step(self, v):
        self.n += v

    def finalize(self):
        return self.n


results = []


def worker(n):
    c = sqlite3.connect(":memory:")
    c.create_function("twice", 1, lambda x: x * 2)
    c.create_aggregate("mysum", 1, Sum)
    query = ("WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 20000) "
             "SELECT sum(twice(x)), mysum(x) FROM c")
    results.append((n, c.execute(query).fetchone()))
    c.close()


ts = [threading.Thread(target=worker, args=(i,)) for i in range(4)]
[t.start() for t in ts]
[t.join() for t in ts]
print(sorted(results))
cx = sqlite3.connect(":memory:")
cx.create_function("boom", 1, lambda x: 1 // 0)
try:
    cx.execute("SELECT boom(1)").fetchone()
except sqlite3.OperationalError as e:
    print("callback raised:", e)
cx.create_collation("rev", lambda a, b: (a < b) - (a > b))
cx.execute("CREATE TABLE t(s)")
cx.executemany("INSERT INTO t VALUES (?)", [("a",), ("c",), ("b",)])
print(cx.execute("SELECT s FROM t ORDER BY s COLLATE rev").fetchall())
seen = []
cx.set_trace_callback(seen.append)
cx.set_authorizer(lambda *a: sqlite3.SQLITE_OK)
cx.execute("SELECT count(*) FROM t").fetchone()
print(seen)
cx.set_progress_handler(lambda: 1, 1)
try:
    cx.execute("SELECT count(*) FROM t").fetchone()
except sqlite3.OperationalError as e:
    print("progress aborted:", e)
cx.close()
