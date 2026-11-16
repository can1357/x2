def capture(value):
    match value:
        case {"x": x, **remaining}:
            pass
    return x, remaining
