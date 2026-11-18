# tier: 6
# features: threading, os, io, gil
# expect: stdout
# FileIO.readall fills its result while other threads run: sizes around the read
# estimate, reads after a seek, files that grow past the estimate, pipes, EAGAIN.
import os, tempfile, threading

def work(index, results):
    path = os.path.join(directory, f'f{index}')
    for size in (0, 1, 8191, 8192, 8193, 70000, (1 << 20) + 3):
        payload = bytes([index]) * size
        with open(path, 'wb') as f:
            f.write(payload)
        with open(path, 'rb') as f:
            whole = f.read()
        with open(path, 'rb', buffering=0) as f:
            f.read(size // 3)
            rest = f.readall()
        results.append(('file', size, whole == payload, rest == payload[size // 3:]))
    with open(path, 'rb', buffering=0) as f, open(path, 'ab') as g:
        g.write(b'x' * 100000)
        g.flush()
        grown = f.readall()
    results.append(('grown', len(grown), grown.endswith(b'x' * 100000)))

directory = tempfile.mkdtemp()
results = []
threads = [threading.Thread(target=work, args=(i, results)) for i in range(4)]
for t in threads:
    t.start()
for t in threads:
    t.join()
for entry in sorted(set(results), key=repr):
    print(entry, results.count(entry))

r, w = os.pipe()
writer = threading.Thread(target=lambda: (os.write(w, b'p' * 200000), os.close(w)))
writer.start()
with open(r, 'rb', buffering=0) as f:
    print('pipe', len(f.readall()))
writer.join()
r, w = os.pipe()
os.set_blocking(r, False)
with open(r, 'rb', buffering=0) as f:
    print('empty nonblocking', f.readall())
    os.write(w, b'abc')
    print('partial nonblocking', f.readall())
    os.close(w)
    print('closed', f.readall())
for name in os.listdir(directory):
    os.unlink(os.path.join(directory, name))
os.rmdir(directory)
