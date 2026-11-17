# tier: 6
# features: mmap
# expect: stdout
import mmap
m = mmap.mmap(-1, 16)
m.write(b"hello")
print(m.tell(), m[:5], len(m), m[0])
m.seek(0)
print(m.read(3), m.find(b"lo"), m.rfind(b"l"), m.find(b"zz"))
m[5:8] = b"abc"
print(m[:8], bytes(m[-2:]))
try:
    m[0:2] = b"x"
except IndexError as error:
    print("IndexError:", error)
try:
    m.seek(100)
except ValueError as error:
    print("ValueError:", error)
m.move(0, 5, 3)
print(m[:8])
m.close()
print(m.closed)
try:
    m[0]
except ValueError as error:
    print("ValueError:", error)
