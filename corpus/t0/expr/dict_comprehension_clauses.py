a = {(x, y): transform(x, y) for x in xs if x for y in ys if y if ready}
def build(xs, ys):
    captured = 3
    return {(x, y): transform(x, y) for x in xs if x for y in ys if y if ready}
b = a
