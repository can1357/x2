match outer:
    case [inner]:
        match inner:
            case {"value": value}:
                result = value
