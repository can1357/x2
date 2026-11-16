N = 4000000

def main():
    x = 0.0
    y = 1.0
    for i in range(N):
        x = x * 0.999 + y / 3.0
        y = y + 0.5
    print(round(x, 6))

main()
