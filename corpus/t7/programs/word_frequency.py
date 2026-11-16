# tier: 7
# features: program, str, dict, sorting, comprehensions
# expect: stdout
def words(text):
    current = []
    for char in text.casefold():
        if char.isalpha():
            current.append(char)
        elif current:
            yield ''.join(current)
            current.clear()
    if current:
        yield ''.join(current)

def index_documents(documents):
    counts, index = {}, {}
    for number, text in enumerate(documents):
        for word in words(text):
            counts[word] = counts.get(word, 0) + 1
            locations = index.setdefault(word, [])
            if not locations or locations[-1] != number:
                locations.append(number)
    return counts, index

documents = ['Red, red fox! Café café.', 'FOX and Straße; STRASSE red.',
             '', 'café 😀 fox naïve', 'last']
counts, index = index_documents(documents)
print('tokens', [list(words(text)) for text in documents])
print('ranking', sorted(counts.items(), key=lambda item: (-item[1], item[0])))
print('index', sorted(index.items()))
for terms in [('red', 'fox'), ('café', 'red'), ('missing',), ()]:
    matches = [i for i in range(len(documents))
               if all(i in index.get(term, []) for term in terms)]
    print('query', terms, matches)
