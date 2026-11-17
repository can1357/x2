# tier: 6
# features: sqlite3, exceptions
# expect: stdout
# sqlite3 execute/executemany/fetch, parameters, Row, rowcount/lastrowid, error classes.
import sqlite3

cx = sqlite3.connect(":memory:")
cx.execute("create table t(i integer primary key, s text, f real, b blob)")
cu = cx.executemany("insert into t(s, f, b) values (?, ?, ?)",
                    [("a", 1.5, b"x"), ("b", None, bytearray(b"yz")), ("\u20ac", -2.0, b"")])
print(cu.rowcount, cu.lastrowid, cx.in_transaction, cx.total_changes)
cx.commit()
print(cx.in_transaction)
cu = cx.execute("select * from t where i >= :lo order by i", {"lo": 2})
print([d[0] for d in cu.description])
print(cu.fetchone(), cu.fetchmany(5), cu.fetchone())
print(cx.execute("select ?, ?, ?", (2**63 - 1, -0.5, None)).fetchone())
cu = cx.execute("insert into t(s) values ('z')")
print(cu.rowcount, cu.lastrowid)
cu = cx.execute("update t set f = 0 where f is null")
print(cu.rowcount)

cx.row_factory = sqlite3.Row
row = cx.execute("select 1 as Alpha, 'two' as beta").fetchone()
print(row.keys(), row["ALPHA"], row[-1], row[0:1], list(row), len(row))
for key in ("gamma", 1.5):
    try:
        row[key]
    except IndexError as e:
        print("IndexError", e)
cx.row_factory = None

def attempt(sql, params=()):
    try:
        cx.execute(sql, params)
    except Exception as e:
        print(type(e).__name__, e, getattr(e, "sqlite_errorname", "-"))

attempt("selec 1")
attempt("select ?", (object(),))
attempt("select ?, ?", (1,))
attempt("select :a", {})
attempt("select :a", (1,))
attempt("select 1; select 2")
attempt("select ?", (2**63,))
cx.execute("create table u(x unique not null)")
cx.execute("insert into u values (1)")
attempt("insert into u values (1)")
attempt("insert into u values (null)")
print([c.__name__ for c in sqlite3.IntegrityError.__mro__])
print(sqlite3.complete_statement("select 1;"), sqlite3.complete_statement("select '"))
cx.close()
try:
    cx.execute("select 1")
except sqlite3.ProgrammingError as e:
    print(e)
