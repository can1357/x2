N = 80

class Node:
    def __init__(self, value, left, right):
        self.value = value
        self.left = left
        self.right = right
        self.hash = None

    def cal_hash(self):
        if self.hash == None:
            if self.value != None:
                self.hash = self.value
            elif self.left != None and self.right != None:
                self.hash = self.left.cal_hash() + self.right.cal_hash()
        return self.hash

def make(d):
    if d > 0:
        return Node(None, make(d - 1), make(d - 1))
    return Node(1, None, None)

def main():
    total = 0
    for i in range(N):
        total += make(12).cal_hash()
    print(total)

main()
