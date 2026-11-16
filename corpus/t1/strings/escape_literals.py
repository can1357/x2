# tier: 1
# features: strings, str
# expect: stdout
print(repr("a\nb\tc\r\0\\\""))
print("\x41\u00e9\U0001f600", r"\n\u1234")
print("ab" "cd", """a
b""")
