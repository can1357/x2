# tier: 6
# features: hash, sys, cpython_suite
# expect: stdout
# SipHash-1-3 str/bytes hashes for every length 0-40 (each tail size, one to five blocks)
# of Latin-1, UCS-2, UCS-4 and bytes payloads, under PYTHONHASHSEED 0, 1 and 12345.
import os, subprocess, sys

code = r"""
base = 'aZ\xe9\x00~' * 9
for length in range(41):
    narrow = base[:length]
    print(length, hash(narrow), hash(narrow.encode('latin-1')),
          hash('\u0101' + narrow[1:]) if length else 0,
          hash('\U00010001' + narrow[1:]) if length else 0)
"""
for seed in ['0', '1', '12345']:
    env = {k: v for k, v in os.environ.items() if not k.startswith('PYTHON')}
    env['PYTHONHASHSEED'] = seed
    out = subprocess.run([sys.executable, '-c', code], env=env, capture_output=True,
                         text=True, check=True).stdout
    print('seed', seed)
    print(out, end='')
