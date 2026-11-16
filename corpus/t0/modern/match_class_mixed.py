subject = incoming
match subject:
    case geometry.Point(x, y=y):
        result = x, y

# Syntax corpus padding.
