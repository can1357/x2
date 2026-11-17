# tier: 6
# features: hash, sys, cpython_suite
# expect: stdout
# str/bytes/memoryview hashes follow CPython's SipHash-1-3 key derivation from
# PYTHONHASHSEED (zero key for 0, lcg_urandom(seed) otherwise), as test_hash checks.
import os, subprocess, sys

code = r"""
import sys
values = ['abc', b'abc', memoryview(b'abc'), 'abcdefghijk', b'\0' * 1000,
          '\u0100bc', '\U00012345x', '', b'']
print([hash(v) for v in values])
print(sys.flags.hash_randomization)
"""
for seed in ['0', '1', '42', '4294967295']:
    env = {k: v for k, v in os.environ.items() if not k.startswith('PYTHON')}
    env['PYTHONHASHSEED'] = seed
    out = subprocess.run([sys.executable, '-c', code], env=env, capture_output=True,
                         text=True, check=True).stdout
    print(seed, out, end='')
