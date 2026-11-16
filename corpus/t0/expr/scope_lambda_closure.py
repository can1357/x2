def outer(value):
    local = value
    maker = lambda argument: lambda: (argument, local, value)
    return maker
result = outer
