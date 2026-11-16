subject = incoming
match subject:
    case {"head": head, **rest}:
        result = rest

# Syntax corpus padding.
