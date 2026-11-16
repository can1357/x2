subject = incoming
match subject:
    case {"name": name, 1: number}:
        result = name, number
    case {}:
        result = None
