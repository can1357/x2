subject = incoming
match subject:
    case [(a, b), [c, *tail]]:
        result = a, b, c, tail

# Syntax corpus padding.
