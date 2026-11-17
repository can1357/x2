# tier: 6
# features: buffer, pep688, bytes, bytearray
# expect: stdout
# Every operation that takes a bytes-like argument accepts a Python class defining
# __buffer__ (PEP 688) and calls __release_buffer__ for each buffer it got.
import struct, binascii, hashlib, zlib, io, array
log = []
class PB:
    def __init__(self, data=b"ab"):
        self.data = data
    def __buffer__(self, flags):
        log.append("get")
        return memoryview(self.data)
    def __release_buffer__(self, view):
        log.append("release")
def run(name, f):
    log.clear()
    try:
        r = f()
        r = repr(r)
    except Exception as e:
        r = f"{type(e).__name__}: {e}"
    print(name, "->", r, log.count("get") == log.count("release"))
p = PB()
cases = [
 ("bytes", lambda: bytes(p)), ("bytearray", lambda: bytearray(p)), ("memoryview", lambda: (lambda m: (bytes(m), m.release())[0])(memoryview(p))),
 ("bytes ==", lambda: b"ab" == p), ("bytes <", lambda: b"aa" < p), ("bytearray ==", lambda: bytearray(b"ab") == p),
 ("bytes +", lambda: b"x" + p), ("bytearray +", lambda: bytearray(b"x") + p), ("p in bytes", lambda: p in b"xaby"),
 ("bytes.join", lambda: b"-".join([p, b"c"])), ("bytearray.join", lambda: bytearray(b"-").join([p, p])),
 ("find", lambda: b"xxab".find(p)), ("count", lambda: b"abab".count(p)), ("startswith", lambda: b"abc".startswith(p)),
 ("endswith tuple", lambda: b"cab".endswith((b"z", p))), ("replace", lambda: b"abab".replace(p, b"Z")),
 ("split", lambda: b"1ab2".split(p)), ("partition", lambda: b"1ab2".partition(p)[0::2]), ("strip", lambda: b"abxba".strip(p)),
 ("translate del", lambda: b"abc".translate(None, p)), ("index", lambda: b"xab".index(p)),
 ("bytearray extend", lambda: (lambda b: (b.extend(p), b)[1])(bytearray(b"x"))),
 ("bytearray +=", lambda: (lambda b: (b.__iadd__(p), b)[1])(bytearray(b"x"))),
 ("bytearray slice", lambda: (lambda b: (b.__setitem__(slice(0, 1), p), b)[1])(bytearray(b"xyz"))),
 ("bytearray find", lambda: bytearray(b"zab").find(p)),
 ("int.from_bytes", lambda: int.from_bytes(p, "big")), ("str(p, enc)", lambda: str(p, "ascii")),
 ("struct.unpack", lambda: struct.unpack("2s", p)), ("binascii.hexlify", lambda: binascii.hexlify(p)),
 ("hashlib.md5", lambda: hashlib.md5(p).hexdigest()), ("zlib.crc32", lambda: zlib.crc32(p)),
 ("BytesIO.write", lambda: (lambda f: (f.write(p), f.getvalue())[1])(io.BytesIO())),
 ("bytes.maketrans", lambda: bytes.maketrans(p, b"xy")), ("memoryview ==", lambda: memoryview(b"ab") == p),
 ("float", lambda: float(PB(b"1.5"))), ("int", lambda: int(PB(b"12"))),
 ("array.frombytes", lambda: (lambda a: (a.frombytes(p), a.tobytes())[1])(array.array("b"))),
 ("bytes.decode via codecs", lambda: __import__("codecs").decode(p, "ascii")),
]
for name, f in cases:
    run(name, f)
