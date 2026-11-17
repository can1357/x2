# tier: 6
# features: py315, unicodedata, unicode
# expect: stdout
# unicodedata reports Unicode 17.0 data for newly assigned characters.
import unicodedata as ud
print(ud.unidata_version)
chars = ["\ua7ce", "\ua7cf", "\U00011de5", "\U000323b0", "\U0001cec0", "\u1acf", "\U00016ff5", "\U0001e6c0"]
for ch in chars:
    print(f"U+{ord(ch):05X}", ud.name(ch), ud.category(ch), ud.bidirectional(ch),
          ud.combining(ch), ud.east_asian_width(ch), ud.decimal(ch, None), ud.numeric(ch, None))
print(ud.lookup("LATIN SMALL LETTER DOUBLE THORN") == "\ua7d3")
print(ud.lookup("TOLONG SIKI DIGIT NINE") == "\U00011de9")
print(ud.name("\U00017019"), ud.name("\U00033479"))
print(ud.category("\u0295"), ud.numeric("\u5146"))
print(ud.normalize("NFD", "\ua7ce") == "\ua7ce", ud.is_normalized("NFC", "\U000323b0"))
print(ud.ucd_3_2_0.category("\ua7ce"), ud.ucd_3_2_0.name("\ua7ce", "<none>"))
try:
    ud.name("\U00033480")
except ValueError as exc:
    print("ValueError", exc)
