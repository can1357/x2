N = 8000

def main():
    den = 3 ** 50000
    rem = 7 ** 28000
    nums = [den * q + rem for q in range(1, 10)]
    s = 0
    for i in range(N):
        s += nums[i % 9] // den
    print(s)

main()
