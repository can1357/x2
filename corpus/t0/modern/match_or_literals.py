subject = incoming
match subject:
    case 1 | 2 | 3:
        result = "small"
    case "a" | "b":
        result = "letter"
