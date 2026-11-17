# tier: 6
# features: threading, os, io
# expect: stdout
# Threads blocked in os.read, FileIO.readinto and BufferedReader.read let other threads run;
# threads waiting for a buffered stream's lock get it in turn (no "reentrant call").
import os
import threading

pause = threading.Event().wait

r, w = os.pipe()
got = []


def reader():
    while chunk := os.read(r, 5):
        got.append(chunk)


t = threading.Thread(target=reader)
t.start()
pause(0.05)
for i in range(3):
    os.write(w, b"abc%d\n" % i)
    pause(0.01)
os.close(w)
t.join()
os.close(r)
print(b"".join(got))

r, w = os.pipe()
raw = open(r, "rb", buffering=0)
target = bytearray(8)
counts = []
t = threading.Thread(target=lambda: counts.append(raw.readinto(target)))
t.start()
pause(0.05)
os.write(w, b"12345678")
t.join()
print(counts, target)
raw.close()
os.close(w)

r, w = os.pipe()
rf = open(r, "rb")
lines = []
ts = [threading.Thread(target=lambda: lines.append(rf.read(4))) for _ in range(3)]
for t in ts:
    t.start()
pause(0.05)
with open(w, "wb") as wf:
    wf.write(b"one\ntwo\nsix\n")
for t in ts:
    t.join()
rf.close()
print(sorted(lines))
