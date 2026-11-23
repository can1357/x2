def match_values(x):
    match x:
        case 0:
            return "zero"
        case -1 | 1:
            return "one"
        case 1.5 | 2 + 3j:
            return "number"
        case "s" | b"b":
            return "string"
        case None:
            return "none"
        case True:
            return "true"
        case _:
            return "other"


def match_sequences(seq):
    match seq:
        case []:
            return 0
        case [x]:
            return x
        case [x, y, *rest]:
            return x, y, rest
        case (first, *_, last):
            return first, last
        case [*_]:
            return None


def match_mappings(m):
    match m:
        case {}:
            return 0
        case {"a": 1, "b": b}:
            return b
        case {"k": v, **rest}:
            return v, rest
        case {1: _, 2.0: x} if x:
            return x


def match_classes(obj, Point):
    match obj:
        case Point(x=0, y=0):
            return "origin"
        case Point(x, y=yy) as p:
            return x, yy, p
        case int(n) | float(n):
            return n
        case str():
            return "str"


def match_or_reordered(v):
    match v:
        case (a, b) | [b, a]:
            return a, b
        case {"x": x} | {"y": x}:
            return x


def match_guard_default(v, limit):
    match v:
        case int() if v > limit:
            return 1
        case _ if limit:
            return 2
    return 3


def match_single_default(v):
    match v:
        case _:
            return v
