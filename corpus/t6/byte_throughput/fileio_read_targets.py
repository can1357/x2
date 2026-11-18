# tier: 6
# features: io, os
# expect: stdout
import io
import os

r, w = os.pipe()
with io.FileIO(r, 'rb') as stream:
    os.set_blocking(r, False)
    print('would block', stream.read(262144), stream.readall())
    payload = bytes(range(100))
    chunks = (payload, payload[::-1], b'z', payload, payload[::-1])
    results = []
    for capacity, chunk in zip((4096, 65536, 262144, 100, 150), chunks):
        os.write(w, chunk)
        results.append(stream.read(capacity))
    print('retained', tuple(results) == chunks,
          all(type(value) is bytes and hash(value) == hash(chunk)
              for value, chunk in zip(results, chunks)))
    output = bytearray(b'------')
    os.write(w, b'abc')
    print('readinto', stream.readinto(output), bytes(output))
    os.write(w, b'all')
    print('readall partial', stream.readall(), stream.readall())
    os.close(w)
    print('eof', stream.read(262144), stream.read(0), stream.readall())
