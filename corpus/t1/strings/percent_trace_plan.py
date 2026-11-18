# tier: 1
# features: strings, formatting
# expect: stdout

class Word(str):
    def __str__(self):
        return "overridden"


def mixed():
    for i in range(160):
        text = ("λ", "猫🙂", "latín", "", "alpha")[i % 5]
        n = i % 35 - 17
        f = n / 4
        if i >= 130:
            text = Word(text)
            n = 2**65 + n
        a = "λ[%s]%%/%02d/%#08x/%+6o" % (text, n, n, n)
        b = "%-08.2s|% 07.2f|%#.3g|%+09.2E|%F" % (text, f, f, f, f)
        c = "%i/%u/%X/%d" % (n, -n, n, 0)
        d = "-%09.2f-" % n
        e = "escaped:%%" % ()
        if i in (0, 120, 129, 130, 159):
            print(repr((a, b, c, d, e)))


def change():
    for i in range(140):
        n = i if i < 120 else (2.9, None, -42, "text")[i % 4]
        try:
            a = "[%04d]" % n
        except TypeError:
            a = "failed integer"
        arg = (n, i) if i < 120 else ((n,), (n, i, 0), n, (n, i))[i % 4]
        try:
            b = "%s/%s" % arg
        except TypeError:
            b = "failed arity"
        c = "%*.*s/%c/%r/%d" % (6, 1, "🙂!", 65, "β", 3.9)
        d = "%(a)s" % {"a": n}
        if i in (0, 119, 120, 121, 122, 123, 139):
            print(repr((a, b, c, d)))


def special():
    for i in range(64):
        x = (-0.0, float("inf"), float("-inf"), float("nan"))[i % 4]
        result = "%.0f,%+09.2f,%#G,% .0e" % (x, x, x, x)
        if i >= 60:
            print(result)


mixed()
change()
special()
