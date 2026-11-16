a = [bound for x in xs if (bound := transform(x))]
b = {(key := x): key + 1 for x in xs}
c = ((last := x) for x in xs)
def collect(xs):
    return [(saved := x * 2) for x in xs if x]
