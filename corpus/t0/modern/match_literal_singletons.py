subject = incoming
match subject:
    case None:
        result = None
    case True:
        result = False
    case False:
        result = True
