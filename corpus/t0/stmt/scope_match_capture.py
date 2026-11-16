def f(value):
    match value:
        case [first, second]:
            return lambda: first
        case {"key": captured}:
            return captured
    return first, second, captured
