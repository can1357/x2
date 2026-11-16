# tier: 6
# features: string
# expect: stdout
from string import Template
class Percent(Template): delimiter = '%'
t = Percent('%x %% ${x}')
print(t.substitute(x='hello'), t.get_identifiers())
