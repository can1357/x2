subject = incoming
match subject:
    case []:
        result = 0
    case [first, second]:
        result = first, second
