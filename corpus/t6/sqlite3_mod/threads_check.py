# tier: 6
# features: sqlite3, threading
# expect: stdout
# check_same_thread: another thread may not use the connection, its cursors or blobs; the
# checks CPython leaves out (in_transaction, interrupt) still work there.
import sqlite3
import threading

own = sqlite3.connect(":memory:")
own.execute("CREATE TABLE b(x)")
own.execute("INSERT INTO b VALUES (zeroblob(4))")
cur = own.cursor()
blob = own.blobopen("b", "x", 1)
errors = []


def other():
    calls = (own.cursor, own.commit, lambda: own.execute("SELECT 1"), cur.fetchone,
             lambda: sqlite3.Cursor(own), blob.read, own.close)
    for fn in calls:
        try:
            fn()
            errors.append("ok")
        except sqlite3.ProgrammingError as e:
            errors.append(str(e).split(".")[0])
    errors.append(own.in_transaction)
    own.interrupt()


th = threading.Thread(target=other)
th.start()
th.join()
print(errors)
blob.close()
print(own.execute("SELECT length(x) FROM b").fetchone())
own.close()
free = sqlite3.connect(":memory:", check_same_thread=False)
th = threading.Thread(target=lambda: print(free.execute("SELECT 1").fetchone()))
th.start()
th.join()
free.close()
