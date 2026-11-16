def f(
    a, /,
    b=1,
    *,
    c,
    **kwargs,
):
    return a, b, c, kwargs
