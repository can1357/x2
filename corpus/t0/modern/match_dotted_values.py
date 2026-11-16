subject = incoming
match subject:
    case Constants.ready:
        result = 1
    case module.Constants.done:
        result = 2
