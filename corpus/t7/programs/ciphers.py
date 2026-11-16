# tier: 7
# features: program, str, arithmetic, generators
# expect: stdout
def caesar(text, shift):
    out = []
    for char in text:
        if 'a' <= char <= 'z':
            char = chr((ord(char) - ord('a') + shift) % 26 + ord('a'))
        elif 'A' <= char <= 'Z':
            char = chr((ord(char) - ord('A') + shift) % 26 + ord('A'))
        out.append(char)
    return ''.join(out)

def vigenere(text, key, decrypt=False):
    if not key or any(not ('a' <= c <= 'z') for c in key.lower()):
        raise ValueError('key must be ASCII letters')
    shifts = [ord(c) - ord('a') for c in key.lower()]
    position = 0
    out = []
    for char in text:
        if 'a' <= char.lower() <= 'z':
            shift = shifts[position % len(shifts)]
            out.append(caesar(char, -shift if decrypt else shift))
            position += 1
        else:
            out.append(char)
    return ''.join(out)

text = 'Attack at dawn! Zebra, é😀 09.'
for shift in (0, 26, -1, 70368744177664):
    encrypted = caesar(text, shift)
    print(shift, encrypted, caesar(encrypted, -shift) == text)
for key in ('lemon', 'A', 'abc'):
    encrypted = vigenere(text, key)
    print(key, encrypted, vigenere(encrypted, key, True) == text)
print('known', vigenere('ATTACKATDAWN', 'LEMON'))
print('empty', repr(vigenere('', 'x')))
for key in ('', 'é', 'a1'):
    try:
        vigenere(text, key)
    except ValueError as error:
        print('bad key', repr(key), type(error).__name__)
