# tier: 6
# features: bytes_methods, bytes, bytearray, istitle
# expect: stdout
for s in [b"", b"abc", b"ABC", b"A b", b"12", b"\xa0", b"\t\r\n"]:
    print(s, s.istitle(), bytearray(s).istitle())
