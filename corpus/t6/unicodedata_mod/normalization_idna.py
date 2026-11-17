# tier: 6
# features: unicodedata, idna, codecs
# expect: stdout
import unicodedata as u
s = "Ǆe\u0301ﬁ①"
for form in ["NFC", "NFD", "NFKC", "NFKD"]:
    print(form, [hex(ord(c)) for c in u.normalize(form, s)], u.is_normalized(form, s))
print("bücher.example".encode("idna"), b"xn--bcher-kva.example".decode("idna"))
print("münchen".encode("punycode"), b"mnchen-3ya".decode("punycode"))
try:
    "a..b".encode("idna")
except UnicodeError as error:
    print("UnicodeError:", error)
try:
    u.normalize("NFX", "a")
except ValueError as error:
    print("ValueError:", error)
