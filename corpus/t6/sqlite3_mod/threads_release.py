# tier: 6
# features: sqlite3, threading
# expect: stdout
# A busy wait and a long query run without the GIL: another thread commits the transaction
# the waiter waits for, and interrupt() from another thread stops a running query.
import os
import sqlite3
import tempfile
import threading

with tempfile.TemporaryDirectory() as tmp:
    path = os.path.join(tmp, "db")
    a = sqlite3.connect(path, isolation_level=None, check_same_thread=False)
    a.execute("CREATE TABLE x(v)")
    a.execute("BEGIN EXCLUSIVE")
    b = sqlite3.connect(path, timeout=20)
    go = threading.Event()


    def committer():
        go.wait()
        total = 0
        for i in range(100000):
            total += i
        a.execute("COMMIT")


    t = threading.Thread(target=committer)
    t.start()
    go.set()
    b.execute("INSERT INTO x VALUES (1)")
    b.commit()
    t.join()
    print(a.execute("SELECT * FROM x").fetchall())
    a.close()
    b.close()

cx = sqlite3.connect(":memory:", check_same_thread=False)
stop = threading.Event()


def interrupter():
    while not stop.wait(0.01):
        cx.interrupt()


t = threading.Thread(target=interrupter)
t.start()
try:
    cx.execute("WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c) "
               "SELECT count(*) FROM c").fetchone()
except sqlite3.OperationalError as e:
    print("interrupted:", e)
stop.set()
t.join()
cx.close()
