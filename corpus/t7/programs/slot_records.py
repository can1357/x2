# tier: 7
# features: program, classes, slots, property, inheritance
# expect: stdout
class Record:
    __slots__ = ('name', '_score')
    def __init__(self, name, score):
        self.name = name
        self.score = score

    @property
    def score(self):
        return self._score

    @score.setter
    def score(self, value):
        if not 0 <= value <= 100:
            raise ValueError('score out of range')
        self._score = value

    @property
    def passed(self):
        return self.score >= 60

    def __iter__(self):
        yield self.name
        yield self.score

    def __eq__(self, other):
        if not isinstance(other, Record):
            return NotImplemented
        return tuple(self) == tuple(other)

class RankedRecord(Record):
    __slots__ = ('rank',)
    def __init__(self, name, score, rank):
        super().__init__(name, score)
        self.rank = rank

records = [RankedRecord('Ada', 90, 1), RankedRecord('Bob', 59, 2), Record('é', 60)]
for record in records:
    print(tuple(record), record.passed, hasattr(record, '__dict__'))
records[1].score += 1
print('updated', tuple(records[1]), records[1].passed)
print('equal', records[0] == Record('Ada', 90), records[0] == ('Ada', 90))
for action in (lambda: setattr(records[0], 'score', 101),
               lambda: setattr(records[0], 'unknown', 2),
               lambda: setattr(records[0], 'passed', False)):
    try:
        action()
    except (ValueError, AttributeError) as error:
        print(type(error).__name__, tuple(records[0]))
print('sorted', [tuple(r) for r in sorted(records, key=lambda r: (-r.score, r.name))])
