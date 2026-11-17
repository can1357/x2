# tier: 6
# features: hashlib, hmac
# expect: stdout
import hashlib, hmac
for name in ["md5", "sha1", "sha224", "sha256", "sha384", "sha512", "sha3_256", "blake2b", "blake2s"]:
    print(name, hashlib.new(name, b"abc").hexdigest()[:32])
h = hashlib.sha256()
h.update(b"a"); h.update(b"bc")
print(h.hexdigest() == hashlib.sha256(b"abc").hexdigest(), h.digest_size, h.block_size, h.name)
print(hashlib.shake_128(b"x").hexdigest(10), hashlib.blake2b(b"k", digest_size=8, key=b"key").hexdigest())
print(hmac.new(b"key", b"message", "sha256").hexdigest())
print(hmac.compare_digest(b"abc", b"abc"), hmac.digest(b"k", b"m", "sha1").hex())
print(hashlib.pbkdf2_hmac("sha256", b"pw", b"salt", 100).hex()[:32])
try:
    hashlib.new("nope")
except ValueError as error:
    print("ValueError:", error)
try:
    hashlib.sha256("text")
except TypeError as error:
    print("TypeError:", error)
