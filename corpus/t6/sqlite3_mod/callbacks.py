# tier: 6
# features: sqlite3
# expect: stdout
# sqlite3 user functions, aggregates, window functions, collations, adapters and converters.
import sqlite3

cx = sqlite3.connect(":memory:")
cx.execute("create table t(i)")
cx.executemany("insert into t values (?)", [(n,) for n in range(1, 6)])
cx.create_function("twice", 1, lambda x: x * 2, deterministic=True)
print(cx.execute("select twice(21), twice('ab'), twice(?)", (b"x",)).fetchone())
cx.create_function("boom", 0, lambda: 1 / 0)
try:
    cx.execute("select boom()")
except sqlite3.OperationalError as e:
    print("OperationalError", e)

class Sum:
    def __init__(self):
        self.total = 0
    def step(self, value):
        self.total += value
    def inverse(self, value):
        self.total -= value
    def value(self):
        return self.total
    def finalize(self):
        return self.total

cx.create_aggregate("mysum", 1, Sum)
print(cx.execute("select mysum(i) from t").fetchone())
cx.create_window_function("wsum", 1, Sum)
print(cx.execute("select wsum(i) over (order by i rows between 1 preceding and current row) from t").fetchall())
cx.create_collation("rev", lambda a, b: (a < b) - (a > b))
print(cx.execute("select group_concat(v, '') from (select char(64 + i) v from t order by v collate rev)").fetchone())

traced = []
cx.set_trace_callback(traced.append)
cx.execute("select ?", ("q",))
cx.set_trace_callback(None)
print(traced)

sqlite3.register_converter("point", lambda b: tuple(map(float, b.split(b";"))))
class Point:
    def __init__(self, x, y):
        self.x, self.y = x, y
    def __conform__(self, protocol):
        if protocol is sqlite3.PrepareProtocol:
            return f"{self.x};{self.y}"
dx = sqlite3.connect(":memory:", detect_types=sqlite3.PARSE_DECLTYPES | sqlite3.PARSE_COLNAMES)
dx.execute("create table p(v point)")
dx.execute("insert into p values (?)", (Point(1, 2),))
print(dx.execute("select v, v as \"w [point]\", v as plain from p").fetchone())
print(sqlite3.adapt(Point(3, 4)), sqlite3.adapt(1.5, sqlite3.PrepareProtocol, "alt"))
with sqlite3.connect(":memory:") as wx:
    wx.execute("create table w(a)")
    wx.execute("insert into w values (1)")
print(wx.in_transaction, list(wx.iterdump())[1:3])
for c in (cx, dx, wx):
    c.close()
