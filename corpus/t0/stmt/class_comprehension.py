class C:
    items = source
    values = [x for x in items]
    mapping = {x: x + 1 for x in items}
    lazy = (x for x in items)
