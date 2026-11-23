# tier: 6
# features: py315, ctypes, hash
# expect: stdout
# _Py_HashSecret through ctypes, as numba reads it: str/bytes hash() is SipHash-1-3 over it.
import ctypes, os, subprocess, sys

M = (1 << 64) - 1


def rotl(x, b):
    return ((x << b) | (x >> (64 - b))) & M


def sipround(v):
    v[0] = (v[0] + v[1]) & M; v[1] = rotl(v[1], 13) ^ v[0]; v[0] = rotl(v[0], 32)
    v[2] = (v[2] + v[3]) & M; v[3] = rotl(v[3], 16) ^ v[2]
    v[0] = (v[0] + v[3]) & M; v[3] = rotl(v[3], 21) ^ v[0]
    v[2] = (v[2] + v[1]) & M; v[1] = rotl(v[1], 17) ^ v[2]; v[2] = rotl(v[2], 32)


def siphash13(k0, k1, data):
    v = [k0 ^ 0x736F6D6570736575, k1 ^ 0x646F72616E646F6D,
         k0 ^ 0x6C7967656E657261, k1 ^ 0x7465646279746573]
    tail = len(data) % 8
    for i in range(0, len(data) - tail, 8):
        m = int.from_bytes(data[i:i + 8], 'little')
        v[3] ^= m; sipround(v); v[0] ^= m
    m = (len(data) << 56) & M | int.from_bytes(data[len(data) - tail:], 'little')
    v[3] ^= m; sipround(v); v[0] ^= m
    v[2] ^= 0xFF
    for _ in range(3):
        sipround(v)
    h = v[0] ^ v[1] ^ v[2] ^ v[3]
    h = h - (1 << 64) if h >= 1 << 63 else h
    return -2 if h == -1 else h


secret = (ctypes.c_uint64 * 3).in_dll(ctypes.pythonapi, '_Py_HashSecret')
k0, k1 = secret[0], secret[1]
for text, unit in [('numba', 'latin-1'), ('café au lait', 'latin-1'),
                   ('Ωmega', 'utf-16-le'), ('\U0001F600x', 'utf-32-le')]:
    print(repr(text), hash(text) == siphash13(k0, k1, text.encode(unit)))
print('bytes', hash(b'abc\0def') == siphash13(k0, k1, b'abc\0def'))
print('cutoff', sys.hash_info.cutoff)

code = ("import ctypes; s = (ctypes.c_ubyte * 24).in_dll(ctypes.pythonapi, '_Py_HashSecret');"
        " print(bytes(s).hex())")
for seed in ['0', '1', '42']:
    env = {k: v for k, v in os.environ.items() if not k.startswith('PYTHON')}
    env['PYTHONHASHSEED'] = seed
    out = subprocess.run([sys.executable, '-c', code], env=env, capture_output=True,
                         text=True, check=True).stdout
    print(seed, out, end='')
