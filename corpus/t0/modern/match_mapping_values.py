subject = incoming
match subject:
    case {Keys.first: first, Keys.second: second}:
        result = first, second

# Syntax corpus padding.
