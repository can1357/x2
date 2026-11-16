x = outside
a = [x for x in xs]
b = [(lambda: x) for x in xs]
class Container:
    x = local
    values = [x for x in source]
