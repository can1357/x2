# tier: 1
# features: formatting, fstrings
# expect: stdout
# Constant format specs in f-strings, swept over ints, floats, strs and other builtins, each
# inside a loop hot enough to be traced; errors print their type and message.

INTS = [0, 1, -1, 7, -42, 999, 1000, -1000, 123456789, -987654321,
        2**46 - 1, -2**46, 2**46, -2**46 - 1, 2**63, -2**100, 10**30]
FLOATS = [0.0, -0.0, 1.5, -2.25, 3.14159, 1e-7, 1e16, 123456.789, -0.0004,
          float("nan"), float("inf"), float("-inf"), 1e300, 2.5e-300, 0.5, 9.9999]
STRS = ["", "a", "hello", "\xe9t\xe9", "\u00fcn\u00efc\u00f6d\u00e9", "\u2605",
        "\U0001F600x", "x" * 20, "tab\there", "quote'\""]
OTHERS = [True, False, None]

SPECS = ["", "d", "5", ">8", "<8", "^9", "=10", "+", "-", " ", "+08", "08", "010,",
         "_", ",", "_x", "#x", "#X", "#o", "#b", "x", "X", "o", "b", ",x", ".2",
         ".3f", "10.2f", "+.1e", "E", "g", ".3g", "G", "%", ".1%", "#g", "z.1f",
         "\u2605^11", "0<6", "*>7,", ".0f", "#.0f", ".2s", "10.3s", "<10s", "=5",
         "+s", "s", "c", "n", ".0", "12_", "abc", ",_", "_,", "40", "_b", "#_x",
         "z", "\xe9<5", "0=+12,.2f", ".30f", ".60e", ".17g", "e", "f", ">030",
         "-^+7", " =9", "#", "#10", "z+", "011_", "08.3", ".2_f", "\U0001F600>4",
         "^", "<", "0", "00", "+#012_x", "-07.3%", "0^9", "x<9,", "016_b", "^20.4e"]

TEMPLATE = '''
def run(values):
    out = []
    for _ in range(4):
        out = []
        for v in values:
            try:
                out.append(f"{v%s}")
            except Exception as error:
                out.append("E:" + type(error).__name__ + ":" + str(error))
    return out
'''


def sweep(spec, conversion=""):
    namespace = {}
    field = conversion + (":" + spec if spec else "")
    exec(TEMPLATE % field, namespace)
    run = namespace["run"]
    for group in (INTS, FLOATS, STRS, OTHERS):
        print(repr(field), "|".join(run(group * 8)[-len(group):]))


for spec in SPECS:
    sweep(spec)
