def compute(items):
    values = [result for item in items if (result := transform(item))]
    match values:
        case [head, *tail] if (length := len(tail)):
            return head, length
    return result
