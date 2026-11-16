# tier: 6
# features: textwrap
# expect: stdout
from textwrap import wrap
for split in [True, False]:
    print(wrap('abc-defgh ij', width=4, break_long_words=split, break_on_hyphens=False))
print(wrap('abc-def-ghi', width=5, break_on_hyphens=True))
