# tier: 6
# features: codecs, cjk, errors
# expect: stdout
for encoding in ["shift_jis", "euc_kr", "big5", "gb2312"]:
    for errors in ["replace", "ignore", "backslashreplace"]:
        print(encoding, errors, b"ab\xff\xfecd".decode(encoding, errors))
    try:
        b"\xff\xfe".decode(encoding)
    except UnicodeDecodeError as error:
        print(encoding, "UnicodeDecodeError:", error.start, error.end, error.reason)
print("Ω€".encode("cp932", "replace"), "Ω".encode("euc_jp"))
print("中".encode("big5").decode("big5"), "中".encode("gb18030").hex())
