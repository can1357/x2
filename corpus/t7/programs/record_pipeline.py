# tier: 7
# features: program, generators, exceptions, finally, dict
# expect: stdout
log = []

def source(lines):
    try:
        for line in lines:
            log.append('read:' + line)
            yield line
    finally:
        log.append('source closed')

def parse(lines):
    try:
        for line in lines:
            try:
                name, amount = line.split(':')
                yield {'name': name.strip(), 'amount': int(amount)}
            except ValueError:
                log.append('invalid:' + line)
    finally:
        lines.close()
        log.append('parser closed')

def positive(records):
    try:
        for record in records:
            if record['amount'] > 0:
                yield record['name'], record['amount'] * 2
    finally:
        records.close()
        log.append('filter closed')

pipe = positive(parse(source(['Ada:3', 'bad', 'Bob:-2', 'Ada:4', 'Eve:0'])))
print('lazy', log)
print('first', next(pipe), log)
totals = {}
for name, amount in pipe:
    totals[name] = totals.get(name, 0) + amount
print('remaining', sorted(totals.items()), log)
log.clear()
pipe = positive(parse(source(['X:1', 'Y:2'])))
print('early', next(pipe))
pipe.close()
print(log)
print('exhausted', next(pipe, 'done'))
