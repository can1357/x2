subject = incoming
match subject:
    case [head] if (derived := transform(head)):
        result = derived

# Syntax corpus padding.
