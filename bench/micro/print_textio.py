import io

N = 500000

def main():
    out = io.TextIOWrapper(io.BufferedWriter(io.BytesIO()), encoding="utf-8")
    for i in range(N):
        print(f'Hello world {i}!', file=out)
    out.flush()
    print(len(out.buffer.raw.getvalue()))

main()
