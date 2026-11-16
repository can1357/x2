N = 3000000

class C:
    def __init__(self):
        self.n = 0
    def add(self, k):
        self.n += k

def main():
    c = C()
    for i in range(N):
        c.add(i)
    print(c.n)

main()
