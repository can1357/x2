# tier: 6
# features: py315, unicodedata, unicode, str
# expect: stdout
# unicodedata.isxidstart/isxidcontinue agree with str.isidentifier.
import unicodedata as ud
samples = ["a", "_", "1", "\u00b7", "\u0301", "\u2118", "\u212e", "\u309b", "\ua7ce", "\U000323b0", "\U00011de0", "$", " ", "\u1acf"]
for ch in samples:
    print(f"U+{ord(ch):04X}", ud.isxidstart(ch), ud.isxidcontinue(ch), ch.isidentifier(), ("a" + ch).isidentifier())
mismatch = [cp for cp in range(0x3000) if ud.isxidstart(chr(cp)) != chr(cp).isidentifier() and chr(cp) != "_"]
print(len(mismatch), [hex(cp) for cp in mismatch[:5]])
