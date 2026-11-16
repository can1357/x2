def f(items):
    values = [saved := item for item in items]
    mapping = {item: (last := item) for item in items}
    return saved, last, values, mapping
pass
