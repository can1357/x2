# tier: 6
# features: string
# expect: stdout
from string import Template
t = Template('$name ${name} $$ $count')
print(t.substitute({'name': 'é', 'count': 3}))
print(t.substitute({'name': 'old', 'count': 0}, name='new'))
