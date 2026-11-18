import io
from collections import defaultdict

N = 80000

def main():
    # A FASTA-like file of 60-column lines; the k-mer counting only reads the last record.
    seed = 42
    pool = bytearray()
    for i in range(4096):
        seed = (seed * 3877 + 29573) % 139968
        pool.append(b'acgt'[seed * 4 // 139968])
    pool = bytes(pool * 2)
    parts = []
    for name, lines in ((b'ONE', N // 2), (b'TWO', N // 2 - 9000), (b'THREE', 9000)):
        parts.append(b'>' + name + b'\n')
        for i in range(lines):
            start = i * 61 % 4096
            parts.append(pool[start:start + 60] + b'\n')
    data = b''.join(parts)

    translation = bytes.maketrans(b'GTCAgtca', b'\x00\x01\x02\x03\x00\x01\x02\x03')
    file = io.BufferedReader(io.BytesIO(data))
    for line in file:
        if line[0] == ord('>') and line[1:6] == b'THREE':
            break
    sequence = bytearray()
    for line in file:
        if line[0] == ord('>'):
            break
        sequence += line
    sequence = sequence.translate(translation, b'\n')

    counts = defaultdict(int)
    mask = (1 << 24) - 1
    bits = 0
    for byte in sequence:
        bits = (bits * 4 + byte) & mask
        counts[bits] += 1
    print(len(sequence), len(counts), max(counts.values()))

main()
