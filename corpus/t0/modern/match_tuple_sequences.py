subject = incoming
match subject:
    case ():
        result = 0
    case (one,):
        result = one
    case first, second:
        result = first
