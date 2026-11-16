# tier: 6
# features: textwrap
# expect: stdout
from textwrap import wrap
print(wrap('a\tb  c\nd', width=6, tabsize=4))
print(wrap(' a  b ', width=4, drop_whitespace=False))
print(wrap('a\nb', width=8, replace_whitespace=False))
