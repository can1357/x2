# tier: 1
# features: py315, unicode, str
# expect: stdout
# Characters assigned in Unicode 17.0 are printable, letters are identifiers.
samples = {
    "CJK Ext J first": "\U000323B0",
    "CJK Ext J last": "\U00033479",
    "Hebe symbol": "\U0001CEC0",
    "Tai Yo": "\U0001E6C0",
    "Sidetic": "\U00010940",
    "Beria Erfe": "\U00016EA0",
    "Combining double caron": "\u1ACF",
    "Tolong Siki digit one": "\U00011DE1",
}
for label, ch in samples.items():
    print(f"{label:24} U+{ord(ch):05X}", ch.isprintable(), ch.isalpha(),
          ch.isidentifier(), ("a" + ch).isidentifier(), ch.isspace(), ascii(ch))
# Ext J ideographs are wide letters usable as identifiers.
ns = {}
exec("\U000323B0 = 42", ns)
print(ns["\U000323B0"], repr("\U000323B0") == "'\U000323B0'")
print(repr("\U00033479\u1acf"), len("\U00033479\u1acf"))
print("\U0001CEC0".upper() == "\U0001CEC0", "x\u1acf".isalpha())
