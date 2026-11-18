# tier: 6
# features: sqlite3, dbm
# expect: stdout
# Closing a connection finalizes statements of cursors nobody references, so
# the close completes: the WAL is checkpointed and other connections see the
# data (test_dbm_sqlite3).
import dbm.sqlite3
import os
import sqlite3
import tempfile

with tempfile.TemporaryDirectory() as tmp:
    path = os.path.join(tmp, "db")
    cx = sqlite3.connect(f"file:{path}?mode=rwc", autocommit=True, uri=True)
    pragma = cx.execute("PRAGMA journal_mode = wal")
    create = cx.execute("CREATE TABLE t (x)")
    insert = cx.execute("INSERT INTO t VALUES (1), (2)")
    reader = cx.execute("SELECT x FROM t")
    print(reader.fetchone())
    # Unreferenced cursors: CPython frees them at once, x2's close finalizes them.
    del pragma, create, insert, reader
    cx.close()
    # A complete close checkpoints the WAL and deletes it and the -shm file; a library
    # built with persistent WAL (Apple's system SQLite) truncates the WAL to 0 bytes and
    # keeps both. An incomplete close leaves the WAL holding the pages.
    files = sorted(os.listdir(tmp))
    if os.path.exists(path + "-wal") and os.path.getsize(path + "-wal") == 0:
        files = [name for name in files if name not in ("db-wal", "db-shm")]
    print(files)
    ro = sqlite3.connect(f"file:{path}?mode=ro&immutable=1", uri=True)
    print(ro.execute("SELECT x FROM t").fetchall())
    ro.close()

    name = os.path.join(tmp, "dbm")
    with dbm.sqlite3.open(name, "c") as db:
        db[b"key"] = b"value"
        db[b"other"] = b"x"
    with dbm.sqlite3.open(name, "r") as db:
        print(db[b"key"], sorted(db.keys()))
    with dbm.sqlite3.open(name, "w") as db:
        del db[b"key"]
        print(list(db.keys()))
