# tier: 6
# features: os
# expect: stdout
import os

r, w = os.pipe()
try:
    os.set_blocking(r, False)
    try:
        os.read(r, 262144)
    except BlockingIOError as error:
        print(type(error).__name__)
    payload = bytes(range(100))
    chunks = (payload, payload[::-1], b'z', payload, payload[::-1])
    results = []
    for capacity, chunk in zip((4096, 65536, 262144, 100, 150), chunks):
        os.write(w, chunk)
        results.append(os.read(r, capacity))
    print('retained', tuple(results) == chunks,
          all(type(value) is bytes and hash(value) == hash(chunk)
              for value, chunk in zip(results, chunks)))
finally:
    os.close(w)
try:
    print('eof', os.read(r, 262144), os.read(r, 0))
finally:
    os.close(r)
try:
    os.read(-1, 262144)
except OSError as error:
    print('bad descriptor', type(error).__name__)
