N = 40000

def main():
    words = ["alpha", "Beta", "gamma", "DELTA"] * 25
    t = 0
    for _ in range(N):
        line = " ".join(words)
        t += len(line.upper().split()) + line.count("a")
    print(t)

main()
