# tier: 6
# features: sqlite3
# expect: stdout
# The rows of statements that write (INSERT ... RETURNING, a PRAGMA that sets) come out
# unchanged although the statement finishes at execute: values of every type, text_factory
# and converters applied at fetch, rowcount updated when the rows run out, and an
# unfetched PRAGMA leaves no transaction behind.
import sqlite3

sqlite3.register_converter("pt", lambda b: ("pt", b))
cx = sqlite3.connect(":memory:", detect_types=sqlite3.PARSE_DECLTYPES, autocommit=True)
cx.execute("CREATE TABLE t (i INTEGER, f REAL, s TEXT, b BLOB, n, p pt)")
cu = cx.execute(
    "INSERT INTO t VALUES (1, 1.5, 'é', x'00ff', NULL, 'a'), (2, -0.0, '', x'', 3, 'b') "
    "RETURNING i, f, s, b, n, p"
)
print(cu.rowcount, cu.description[0][0])
print(cu.fetchone())
cx.text_factory = bytes
print(cu.fetchone(), cu.rowcount)
print(cu.fetchone(), cu.rowcount)
cx.text_factory = str
cu = cx.execute("UPDATE t SET i = i + 10 RETURNING i")
print(next(cu), cx.in_transaction)
print(list(cu), cu.rowcount)
print(cx.execute("DELETE FROM t WHERE i = 11 RETURNING s").fetchall())
print(cx.execute("PRAGMA user_version = 7").fetchall())
cx.execute("PRAGMA journal_mode = memory")
print(cx.in_transaction, cx.execute("PRAGMA user_version").fetchone())
cu = cx.execute("INSERT INTO t (i) VALUES (5) RETURNING i")
cu.close()
print(cx.execute("SELECT i FROM t ORDER BY i").fetchall())
