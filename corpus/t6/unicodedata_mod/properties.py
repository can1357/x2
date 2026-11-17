# tier: 6
# features: unicodedata
# expect: stdout
import unicodedata as u
for ch in ["A", "é", "٣", "½", "\u00a0", "𝄞", "\u0301", "中", "\U0001f600"]:
    print(repr(ch), u.name(ch, "?"), u.category(ch), u.bidirectional(ch), u.combining(ch),
          u.decimal(ch, None), u.digit(ch, None), u.numeric(ch, None), u.east_asian_width(ch), u.mirrored(ch))
print(u.lookup("LATIN SMALL LETTER E WITH ACUTE"), u.unidata_version)
try:
    u.lookup("NO SUCH CHARACTER NAME")
except KeyError as error:
    print("KeyError:", error)
try:
    u.name("\x00")
except ValueError as error:
    print("ValueError:", error)
