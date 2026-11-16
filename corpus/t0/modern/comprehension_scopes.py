class Scope:
    values = [item for item in source]
    pairs = [(left, right) for left in source for right in other]
def function(source):
    values = [item for item in source]
    return values, source
