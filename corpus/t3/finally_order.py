# tier: 3
# features: exceptions, finally, control-flow
# expect: stdout
def attempt(kind):
    log = []
    try:
        log.append("try")
        if kind == "raise":
            raise ValueError("boom")
        if kind == "return":
            return log + ["returned"]
    except ValueError as e:
        log.append(f"except {e}")
    else:
        log.append("else")
    finally:
        log.append("finally")
    return log


for kind in ("ok", "raise", "return"):
    print(kind, attempt(kind))


def finally_wins():
    try:
        return "try"
    finally:
        print("finally runs before the return")


print(finally_wins())


def loop_with_finally():
    out = []
    for i in range(4):
        try:
            if i == 1:
                continue
            if i == 3:
                break
            out.append(i)
        finally:
            out.append(f"f{i}")
    return out


print(loop_with_finally())
try:
    try:
        raise KeyError("inner")
    finally:
        print("cleanup")
except KeyError as e:
    print("caught", repr(e), e.args)
