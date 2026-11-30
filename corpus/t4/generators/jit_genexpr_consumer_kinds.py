# tier: 4
# features: generators, genexpr, jit
# expect: stdout
# Every builtin consumer of a generator expression (sum, min, max, sorted, set, str.join,
# tuple, dict, any, all), in a function hot enough for its own trace, warmed on one kind of
# item and then given others: strs, floats, bools, an object with reflected operators, and
# predicates (comparisons, `is None`, `not`) whose outcome differs from the warm-up's. Each
# result, or the exception's type, is CPython's. (`anyf` caught an unguarded truth.)


class Big:
    def __radd__(self, other): return "radd"
    def __lt__(self, other): return False
    def __gt__(self, other): return False
def s1(a): return sum(x for x in a)
def mn(a): return min(x for x in a)
def mx(a): return max(x for x in a)
def srt(a): return sorted(x for x in a)
def st(a): return len(set(x for x in a))
def jn(a): return "-".join(x for x in a)
def tp(a): return tuple(x for x in a)
def dc(a): return dict((x, 1) for x in a)
def any2(a): return any(x for x in a)
def all2(a): return all(x for x in a)
def allstr(a): return all(x == "a" for x in a)
def anyf(a): return any(x > 0.5 for x in a)
def allis(a): return all(x is None for x in a)
def allnot(a): return all(not x for x in a)
def chk(fn, warm, probes):
    for i in range(3000):
        fn(warm[i % len(warm)])
    out = []
    for p in probes:
        try: out.append(repr(fn(p)))
        except Exception as e: out.append(type(e).__name__)
    print(fn.__name__, out)
chk(s1, [[5], [7]], [["s"], [Big()], [2.5], [True], [1, 2]])
chk(mn, [[5, 3], [7, 1]], [["b", "a"], [2.5, 1], [1, 2.5], [True, 0]])
chk(mx, [[5, 3], [7, 1]], [["b", "a"], [2.5, 1], [1, 2.5]])
chk(srt, [[5, 3], [7, 1]], [["b", "a"], [2.5, 1], [1, "a"]])
chk(st, [[5, 3], [7, 1]], [["b", "a"], [[1], 2], [1, 1.0]])
chk(jn, [["a", "b"], ["c"]], [[1, "a"], ["x"]])
chk(tp, [[5, 3]], [["b"], [None]])
chk(dc, [[5, 3]], [["b"], [[1]]])
chk(any2, [[0, 0], [0, 1], [1, 0]], [[0, 0], [0, 1], ["", "x"], [None, 0], [[], [1]], [0.0, 0.5]])
chk(all2, [[1, 1], [0, 1], [1, 0]], [[1, 1], [1, 0], ["x", ""], [[1], []], [0.5, 0.0]])
chk(allstr, [["a", "a"], ["a", "b"], ["b", "a"]], [["a", "a"], ["a", "b"], ["b", "a"]])
chk(anyf, [[0.1, 0.9], [0.1, 0.2], [0.9, 0.1]], [[0.1, 0.9], [0.1, 0.2], [0.9, 0.1]])
chk(allis, [[None, None], [None, 1], [1, None]], [[None, None], [None, 1], [1, None]])
chk(allnot, [[0, 0], [0, 1], [1, 0]], [[0, 0], [0, 1], [1, 0]])
