def collect(items):
    for head, *tail in items:
        yield head, *tail
    yield (*items,)
    return head, *tail
