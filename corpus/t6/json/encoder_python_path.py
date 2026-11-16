# tier: 6
# features: json
# expect: stdout
import json
encoder = json.JSONEncoder(ensure_ascii=False, sort_keys=True)
x = {'b': [2, 3], 'a': 'é'}
print(''.join(encoder.iterencode(x, _one_shot=False)))
decoder = json.JSONDecoder()
print(decoder.raw_decode('[1,2] trailing'))
