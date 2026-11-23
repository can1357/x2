from __future__ import annotations


def nested_annotated():
    def f(a: int, b: list[str] = [], *args: *Ts, c: dict[str, "X"] | None = None, **kw: float) -> tuple[int, ...]:
        return a
    def g(x: lambda y: y + 1, z: f"{x!r:>{w}}" = 0) -> -1.5e-7 if c else 1e400:
        pass
    def h(p: a.b[1:2, ::3], q: [i for i in s if i], r: a if b else (c, d), s: {**d, 'k': v}) -> not a or b and c:
        pass
    return f, g, h


def class_annotations():
    class C:
        x: int
        y: "str" = "s"
        if cond:
            z: list[int] = []
        def m(self) -> C:
            return self
    return C


def unprintable_annotations():
    def f(a: "é\u200b\u0378", b: "tab\there\x7f\x85", c: "'quote\"" = 1) -> "\U0001f600\ue000\U000e0001\u00a0":
        pass
    return f
