# A mapping rest capture before more items.
match value:
    case {"a": 1, **rest, "b": 2}:
        pass
