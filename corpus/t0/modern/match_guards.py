subject = incoming
match subject:
    case [head, *tail] if head > 0 and tail:
        result = tail
    case value if predicate(value):
        result = value
