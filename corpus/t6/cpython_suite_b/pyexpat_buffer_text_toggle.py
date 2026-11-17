# tier: 6
# features: pyexpat, cpython_suite
# expect: stdout
# With buffer_text on, a CharacterDataHandler that turns buffering off while a flush runs
# still receives the data that did not fit (my_CharacterDataHandler; test_pyexpat).
from xml.parsers import expat

for size in (2, 3, 64):
    parser = expat.ParserCreate()
    parser.buffer_size = size
    parser.buffer_text = True
    seen = []
    def consume(text):
        seen.append(text)
        if len(seen) == 1:
            parser.buffer_text = False
    parser.CharacterDataHandler = consume
    parser.Parse(b'<r>a&#65;bc<x/>de&#66;fg</r>', True)
    print(size, seen, parser.buffer_text)

parser = expat.ParserCreate()
parser.buffer_text = True
parser.buffer_size = 4
seen = []
def replace(text):
    seen.append(('first', text))
    parser.CharacterDataHandler = lambda text: seen.append(('second', text))
parser.CharacterDataHandler = replace
parser.Parse(b'<r>abc&#68;efghij<y/>kl</r>', True)
print(seen)
