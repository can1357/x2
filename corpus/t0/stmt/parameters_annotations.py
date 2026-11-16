def f(a: int, /, b: "B" = None, *args: str, c: bytes, **kwargs: object) -> tuple[int, str]:
    return a, args
def g() -> None:
    pass
pass
