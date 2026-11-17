# tier: 6
# features: io, pathlib, os
# expect: stdout
# open() converts path-like objects with os.fspath: every layer's .name is the str/bytes path.
import io
import os
import pathlib
import tempfile

directory = tempfile.mkdtemp()
path = pathlib.Path(directory) / 'data.txt'
path.write_text('hello\n')


def describe(stream):
    layers = []
    while stream is not None:
        name = stream.name
        layers.append((type(stream).__name__, type(name).__name__,
                       name.replace(directory, '<dir>') if isinstance(name, str) else name))
        stream = getattr(stream, 'buffer', None) or getattr(stream, 'raw', None)
    return layers


for mode in ('r', 'rb', 'r+b', 'a', 'wb'):
    with open(path, mode) as stream:
        print(mode, describe(stream))
with open(path, 'rb', buffering=0) as stream:
    print('unbuffered', describe(stream))
with io.open(path) as stream:
    print('io.open', describe(stream)[0])


class Custom:
    def __fspath__(self):
        return os.fsencode(path)


with open(Custom(), 'rb') as stream:
    print('bytes path', type(stream.name).__name__, stream.raw.name == os.fsencode(path))
descriptor = os.open(path, os.O_RDONLY)
with open(descriptor, 'rb') as stream:
    print('fd', type(stream.name).__name__, stream.name == descriptor)
with io.FileIO(path) as stream:
    print('FileIO keeps', type(stream.name).__name__)
for bad in (1.5, None, 2 ** 70, str(path) + "\0", os.fsencode(path) + b"\0"):
    try:
        open(bad, "rb", closefd=False)
    except Exception as error:
        print(type(error).__name__, error)
os.remove(path)
os.rmdir(directory)
