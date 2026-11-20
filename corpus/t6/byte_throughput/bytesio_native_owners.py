# tier: 6
# features: io, bytesio
# expect: stdout
import io


def refuse(stream, label):
    try:
        stream.write(b'!')
    except BufferError:
        print(label + ': blocked')
    else:
        raise AssertionError(label + ': write accepted a live export')


mapping_stream = io.BytesIO(b'abc')


class Key:
    def __hash__(self):
        refuse(mapping_stream, 'dict hash')
        return 42


class Mapping:
    def keys(self):
        return [Key()]

    def __getitem__(self, key):
        return mapping_stream.getbuffer()


result = {}
result.update(Mapping())
view = next(iter(result.values()))
assert view.tobytes() == b'abc'
view.release()

slice_stream = io.BytesIO(b'abc')
parent = slice_stream.getbuffer()


class Bound:
    def __index__(self):
        parent.release()
        refuse(slice_stream, 'slice bound')
        return 1


child = parent[Bound():]
assert child.tobytes() == b'bc'
child.release()
