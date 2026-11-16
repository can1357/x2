# tier: 6
# features: string
# expect: stdout
from string import Formatter
class F(Formatter):
    def get_value(self, key, args, kwargs):
        if key == 'missing': return 'fallback'
        return super().get_value(key, args, kwargs)
print(F().format('{0} {missing}', 'value'))
