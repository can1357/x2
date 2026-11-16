# tier: 5
# features: misc_syntax, syntax
# expect: stdout
items = [[1]]
def container():
 print('container')
 return items
def index():
 print('index')
 return 0
def rhs():
 print('rhs')
 return [2]
old = items[0]
container()[index()] += rhs()
print(items, old, old is items[0])
