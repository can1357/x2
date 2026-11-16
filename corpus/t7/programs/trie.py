# tier: 7
# features: program, classes, dict, generators, recursion
# expect: stdout
class Trie:
    def __init__(self):
        self.root = {}

    def add(self, word):
        node = self.root
        for char in word:
            node = node.setdefault(char, {})
        node[None] = True

    def words(self, prefix=''):
        node = self.root
        for char in prefix:
            if char not in node:
                return
            node = node[char]
        def walk(node, text):
            if None in node:
                yield text
            for char in sorted(key for key in node if key is not None):
                yield from walk(node[char], text + char)
        yield from walk(node, prefix)

    def remove(self, word):
        def visit(node, pos):
            if pos == len(word):
                if None not in node:
                    raise KeyError(word)
                del node[None]
            else:
                char = word[pos]
                child = node[char]
                if visit(child, pos + 1):
                    del node[char]
            return not node
        visit(self.root, 0)

trie = Trie()
for word in ('', 'car', 'cart', 'cat', 'car', 'é', 'é😀', 'dog'):
    trie.add(word)
print('all', list(trie.words()))
for prefix in ('ca', 'car', 'é', 'missing'):
    print(prefix, list(trie.words(prefix)))
for word in ('car', '', 'missing', 'cart'):
    try:
        trie.remove(word)
        print('removed', repr(word), list(trie.words()))
    except KeyError as error:
        print('missing', type(error).__name__)
