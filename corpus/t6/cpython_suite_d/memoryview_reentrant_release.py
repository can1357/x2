# tier: 6
# features: memoryview, buffer, cpython_suite
# expect: stdout
# A memoryview counts as exported while hash() runs its exporter's __hash__ and while hex()
# runs its separator's methods: release() from them raises BufferError (CPython gh-142664,
# gh-143195; test_memoryview test_hash_use_after_free / test_hex_use_after_free).
import array


class E(array.array):
    def __hash__(self):
        try:
            mv.release()
        except BufferError as error:
            print("release in __hash__:", error)
            raise
        self.clear()
        return 123


v = E("B", b"A" * 16)
mv = memoryview(v).toreadonly()
for attempt in (hash, mv.__hash__):
    try:
        attempt(mv) if attempt is hash else attempt()
    except BufferError as error:
        print("hash:", type(error).__name__, error)
print(len(v), mv.tobytes()[:4])

ba = bytearray(b"A" * 8)
view = memoryview(ba)


class S(bytes):
    def __len__(self):
        view.release()
        ba.clear()
        return 1


try:
    view.hex(S(b":"))
except BufferError as error:
    print("hex:", type(error).__name__, error)
print(len(ba), view.hex(":", 2))
view.release()
print(repr(view).startswith("<released memory at 0x"))
