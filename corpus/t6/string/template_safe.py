# tier: 6
# features: string
# expect: stdout
from string import Template
t = Template('$known $unknown ${missing} $$')
print(t.safe_substitute(known='yes'))
try: t.substitute(known='yes')
except Exception as e: print(type(e).__name__)
