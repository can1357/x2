# tier: 6
# features: py315, unicodedata, unicode
# expect: stdout
# Grapheme-related properties and iter_graphemes (new in 3.15).
import unicodedata as ud
text = "e\u0301\U0001F468\u200d\U0001F469\u200d\U0001F467\U0001F1EB\U0001F1F7\r\nab\u0915\u094d\u0937"
clusters = list(ud.iter_graphemes(text))
print(len(text), len(clusters))
print([ascii(str(c)) for c in clusters])
print(type(clusters[0]).__name__ if clusters else None)
for ch in ["a", "\u0301", "\u200d", "\U0001F1EB", "\r", "\n", "\u1100", "\u0915", "\u094d", "\U0001F600", "\u00a9"]:
    print(f"U+{ord(ch):04X}", ud.grapheme_cluster_break(ch), ud.indic_conjunct_break(ch), ud.extended_pictographic(ch))
print(list(ud.iter_graphemes("")), [str(g) for g in ud.iter_graphemes("abc")])
print([str(g) for g in ud.iter_graphemes("abcdef", 2, 4)])
