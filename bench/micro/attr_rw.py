N = 4000000

class P:
    def __init__(self):
        self.x = 0
        self.y = 1

def main():
    p = P()
    for i in range(N):
        p.x += p.y
    print(p.x)

main()
