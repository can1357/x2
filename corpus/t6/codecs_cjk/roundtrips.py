# tier: 6
# features: codecs, cjk
# expect: stdout
text = "日本語テキスト・漢字かな"
for encoding in ["shift_jis", "euc_jp", "iso2022_jp", "cp932"]:
    encoded = text.encode(encoding)
    print(encoding, encoded.hex()[:24], encoded.decode(encoding) == text)
for encoding, sample in [("gbk", "简体中文"), ("gb18030", "简体中文😀"), ("big5", "繁體中文"), ("euc_kr", "한국어"),
                         ("cp949", "한국어"), ("hz", "中文")]:
    encoded = sample.encode(encoding)
    print(encoding, encoded.hex()[:24], encoded.decode(encoding) == sample)
try:
    "😀".encode("shift_jis")
except UnicodeEncodeError as error:
    print("UnicodeEncodeError:", error)
print(b"\x82\xa0\xff".decode("shift_jis", "replace"), "€".encode("gbk", "xmlcharrefreplace"))
