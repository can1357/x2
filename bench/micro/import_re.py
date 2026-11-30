# Cold import: The imports of PLB's regex-redux program.
# A cold-start row (corpus/tools/micro.py): each run is a fresh process.
import re

print(re.sub('[0-9]', '#', 'a1b22'))
