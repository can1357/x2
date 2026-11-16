subject = incoming
match subject:
    case [first, *middle, last]:
        result = middle
    case [*rest]:
        result = rest
