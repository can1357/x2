match value:
    case +1:
        pass
    case +1.5:
        pass
    case +2j:
        pass
    case +1 + 2j:
        pass
    case +1.5 - 2j:
        pass
    case [+1, -1, +0]:
        pass
    case {+1: one, -2: two}:
        pass
    case Point(x=+3, y=-3):
        pass
    case +4 | -4:
        pass
