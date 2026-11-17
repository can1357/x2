# Dict unpacking in a generator expression.
values = list(
    (**mapping for mapping in mappings))
