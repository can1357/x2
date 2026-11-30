# RUN: %tiers %s
# STDOUT: ok
# str repetition and padding: every fill width against every text width, short and bulk runs.


def check(got, want):
    assert got == want, (got[:24], want[:24], len(got), len(want))
    assert got.isascii() == want.isascii(), (got[:24], got.isascii())


for n in (3, 17, 1000, 70_000):
    for fill in ("-", "é", "ā", "😀"):
        for text in ("x", "é", "ā", "😀", "ab"):
            w = n + len(text)
            left = n // 2 + (n & w & 1)
            check(text.ljust(w, fill), text + fill * n)
            check(text.rjust(w, fill), fill * n + text)
            check(text.center(w, fill), fill * left + text + fill * (n - left))
            check(format(text, f"{fill}<{w}"), text + fill * n)
            check(format(text, f"{fill}^{w}"), fill * (n // 2) + text + fill * (n - n // 2))
            check(f"{text:{fill}>{w}}", fill * n + text)
            check(format(text + "😀", f"{fill}<{w}.{len(text)}"), text + fill * n)
    for unit in ("a", "ab", "é", "ā", "😀", "ā😀", "\ud800"):
        want = "".join([unit] * n)
        check(unit * n, want)
        check(n * unit, want)
        grown = unit
        grown *= n
        check(grown, want)
    check("5".zfill(n + 1), "0" * n + "5")
    check("-ā".zfill(n + 2), "-" + "0" * n + "ā")
    check(format("aé", f"*<{n}.1"), "a" + "*" * (n - 1))
    check(format("éa", f"*>{n}.1"), "*" * (n - 1) + "é")
empty = ""
assert format("abc", ".0") is empty and format("abc", "1.0") is chr(32) and format("ab", "*<1.1") is chr(97)
print("ok")
