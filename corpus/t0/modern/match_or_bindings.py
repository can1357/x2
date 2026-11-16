subject = incoming
match subject:
    case [x] | (x,):
        result = x

# Syntax corpus padding.
