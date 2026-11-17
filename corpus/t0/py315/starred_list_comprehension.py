# Iterable unpacking in a list comprehension (PEP 798, Python 3.15).
# Valid since 3.15: this was an error case before.
value = [*x for x in xs]
# Nothing else follows.
