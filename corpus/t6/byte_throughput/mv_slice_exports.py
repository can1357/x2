# tier: 6
# features: memoryview, pep688
# expect: stdout

# Slices of a bytearray view pin the array; releasing them unpins it.
arr = bytearray(b'0123456789')
av = memoryview(arr)
part = av[2:6]
av.release()
print(part.tobytes(), part.obj is arr)
try:
    arr.append(1)
except BufferError as e:
    print('pinned', e)
part[0] = ord('X')
print(arr)
part.release()
arr.append(ord('!'))
print(arr)

# Exporting a slice counts on the slice, not on its parent.
base = memoryview(bytearray(8))
child = base[2:6]
grand = memoryview(child)
try:
    base.release()
except BufferError as e:
    print('base', e)
child.release()
print(grand.tobytes(), 'released' in repr(child), 'released' in repr(base))
grand.release()

# A slice of a PEP 688 exporter's view keeps the Python export until released.
class Exporter:
    def __init__(self):
        self.data = bytearray(b'python-buffer')
        self.released = 0
    def __buffer__(self, flags):
        return memoryview(self.data)
    def __release_buffer__(self, view):
        self.released += 1

e = Exporter()
pv = memoryview(e)
ps = pv[2:8]
print(ps.tobytes(), ps.obj is e)
ps.release()
pv.release()
print('python released', e.released)

