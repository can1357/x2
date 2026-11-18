# tier: 6
# features: sqlite3, dbm
# expect: stdout
# A cursor nobody references leaves no statement running: an autocommit connection's writes
# reach other connections at once and VACUUM runs (dbm.sqlite3); a reachable cursor keeps
# reading the old database across a re-initialization.
import dbm.sqlite3
import os
import sqlite3
import tempfile

with tempfile.TemporaryDirectory() as tmp:
    name = os.path.join(tmp, "dbm")
    with dbm.sqlite3.open(name, "c") as db:
        db["key"] = "value"
        db["key"] = "other"
        db["new"] = "x"
        del db["new"]
        with sqlite3.connect(name) as cx:
            print(cx.execute("SELECT key, value FROM Dict").fetchall())
        cx.close()
        db.reorganize()
        print(len(db), db.keys())

cx = sqlite3.connect(":memory:")
cx.execute("CREATE TABLE foo (bar)")
cx.executemany("INSERT INTO foo VALUES (?)", [(v,) for v in range(4)])
cu = cx.execute("SELECT bar FROM foo")
print(cu.fetchmany(2))
cx.__init__(":memory:")
print(cu.fetchall())
cx.close()
