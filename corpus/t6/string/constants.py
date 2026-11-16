# tier: 6
# features: string
# expect: stdout
import string
print(string.ascii_lowercase, string.ascii_uppercase)
print(string.digits, string.hexdigits, string.octdigits)
print(repr(string.whitespace), string.punctuation)
print(string.ascii_letters == string.ascii_lowercase + string.ascii_uppercase)
print(len(string.printable), len(set(string.printable)))
