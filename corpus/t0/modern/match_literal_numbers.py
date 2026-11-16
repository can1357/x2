subject = incoming
match subject:
    case 0:
        result = 0
    case 0xFF:
        result = 1
    case 1_000.25:
        result = 2
