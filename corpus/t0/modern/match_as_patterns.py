subject = incoming
match subject:
    case [first, *rest] as whole:
        result = whole, first, rest

# Syntax corpus padding.
