subject = incoming
match subject:
    case (((Constants.ready))):
        result = 1
    case (captured):
        result = captured
