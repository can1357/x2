# tier: 6
# features: hashlib
# expect: stdout
import hashlib
h = hashlib.md5(b"prefix-")
clone = h.copy()
h.update(b"a")
clone.update(b"b")
print(h.hexdigest(), clone.hexdigest(), h.digest() != clone.digest())
for name in ["sha1", "sha512", "sha3_224", "blake2b"]:
    whole = hashlib.new(name, b"x" * 1000).hexdigest()
    parts = hashlib.new(name)
    for i in range(0, 1000, 37):
        parts.update(b"x" * min(37, 1000 - i))
    print(name, parts.hexdigest() == whole, len(whole))
print(sorted(n for n in hashlib.algorithms_guaranteed if n.startswith("sha3")))
print(hashlib.file_digest(__import__("io").BytesIO(b"abc"), "sha256").hexdigest()[:16])
