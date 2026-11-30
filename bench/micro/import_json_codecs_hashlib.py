# Cold import: The imports of PLB's json-serde program.
# A cold-start row (corpus/tools/micro.py): each run is a fresh process.
import json, codecs, hashlib

print(json.dumps({'a': 1}), codecs.lookup('utf-8').name, hashlib.md5(b'').hexdigest())
