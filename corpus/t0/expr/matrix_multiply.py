a = left @ middle @ right
b = left * middle @ right / scale
c = left @ (middle + right)
def matrix(a, b):
    return -a @ b ** 2
