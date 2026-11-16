# tier: 6
# features: str_methods, str, encode
# expect: stdout
for errors in ["ignore", "replace", "backslashreplace", "xmlcharrefreplace", "namereplace"]:
    print("Aé😀".encode("ascii", errors))
print("\ud800".encode("utf-8", "surrogatepass"))
try:
    "é".encode("ascii")
except UnicodeEncodeError as e:
    print(type(e).__name__)
