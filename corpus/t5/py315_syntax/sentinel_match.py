# tier: 5
# features: py315, sentinel, match
# expect: stdout
# Sentinels in match statements: value patterns compare by identity/equality.
import enum
MISSING = sentinel("MISSING")
class Ns:
    END = sentinel("END")
def classify(value):
    match value:
        case Ns.END:
            return "end marker"
        case None:
            return "none"
        case sentinel():
            return f"other sentinel {value!r}"
        case {"k": Ns.END}:
            return "mapping with END"
        case [first, *_] if first is MISSING:
            return "list starting with MISSING"
        case _:
            return "value"
print(classify(Ns.END), classify(None), classify(MISSING), classify(sentinel("END")))
print(classify({"k": Ns.END}), classify(frozendict(k=Ns.END)), classify([MISSING, 1]), classify(3))
match MISSING:
    case x if x is MISSING:
        print("guard identity", x)
