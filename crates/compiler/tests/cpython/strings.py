def fstrings(a, b):
    x = f"{a}"
    y = f"{a!r:>{b}} and {b!s} {a!a:10}"
    z = f"plain"
    w = f"{a=}"
    return x, y, z, w


def percent_format(a, b):
    p = "%s and %r" % (a, b)
    q = "%5s|%-3r|%.2a|%%" % (a, b, a)
    r = "%d" % (a,)
    s = "%s %s" % (a,)
    t = "%s" % a
    return p, q, r, s, t


def docstring_multiline():
    """First line.

        Indented more.
    Back.
	Tab.
    """
    return None


def string_statements():
    "docstring"
    "not a docstring"
    return 1


def template(a):
    return t"x {a} y {a!r:>3}"
