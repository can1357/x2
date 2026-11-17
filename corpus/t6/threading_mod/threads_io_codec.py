# tier: 6
# features: threading, zlib, hashlib, bz2, lzma
# expect: stdout
# Hashing and compression of large buffers from several threads, each on its own object and
# several on one shared object (its lock serializes them, CPython's ENTER_HASHLIB/ENTER_ZLIB).
import bz2
import hashlib
import lzma
import threading
import zlib

chunk = bytes(range(256)) * 512
shared_hash = hashlib.sha256()
shared_md5 = hashlib.md5()
shared_zlib = zlib.compressobj()
pieces = []
own = {}
gate = threading.Lock()


def work(n):
    data = chunk * (n + 1)
    own[n] = (hashlib.sha1(data).hexdigest()[:12], zlib.crc32(data), zlib.adler32(data),
              len(zlib.decompress(zlib.compress(data))), len(bz2.decompress(bz2.compress(data))),
              len(lzma.decompress(lzma.compress(data))), hashlib.blake2b(data).hexdigest()[:12])
    for _ in range(4):
        shared_hash.update(chunk)
        shared_md5.update(chunk)
        with gate:
            pieces.append(shared_zlib.compress(chunk))


ts = [threading.Thread(target=work, args=(n,)) for n in range(4)]
for t in ts:
    t.start()
for t in ts:
    t.join()
for n in sorted(own):
    print(n, own[n])
print(shared_hash.hexdigest() == hashlib.sha256(chunk * 16).hexdigest())
print(shared_md5.hexdigest() == hashlib.md5(chunk * 16).hexdigest())
stream = b"".join(pieces) + shared_zlib.flush()
print(zlib.decompress(stream) == chunk * 16)
copies = [shared_hash.copy() for _ in range(3)]
print(len({c.hexdigest() for c in copies}))
