# tier: 6
# features: textwrap
# expect: stdout
from textwrap import shorten
print(shorten('  alpha   beta gamma ', width=15))
print(shorten('alpha beta gamma', width=10, placeholder='..'))
print(shorten('abcdefgh', width=5, placeholder='!'))
print(shorten('', width=5))
