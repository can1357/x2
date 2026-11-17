# tier: 6
# features: py315, unicodedata, unicode
# expect: stdout
# unicodedata.block (new in 3.15).
import unicodedata as ud
for ch in ["A", "\u00e9", "\u0416", "\u4e00", "\U0001F600", "\U000323b0", "\U0001cec0", "\U00011de0", "\u1acf", "\U0010ffff", "\U000e0001", "\u0378"]:
    print(f"U+{ord(ch):04X}", ud.block(ch))
print(ud.block("\x00"), "|", ud.block("\U0003fffe"))
for bad in ("", "ab", 65):
    try:
        ud.block(bad)
    except TypeError as exc:
        print("TypeError", exc)
