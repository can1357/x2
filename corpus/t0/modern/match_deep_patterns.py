subject = incoming
match subject:
    case {"node": Tree([Leaf(value) | Branch(value)], child={"items": [first, *rest]})} as tree:
        result = tree, value, first, rest

# Syntax corpus padding.
