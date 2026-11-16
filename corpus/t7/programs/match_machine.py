# tier: 7
# features: program, match, classes, state_machine
# expect: stdout
class Session:
    def __init__(self):
        self.state = 'idle'
        self.user = None
        self.items = []

    def handle(self, event):
        match self.state, event:
            case 'idle', {'op': 'login', 'user': str(name)} if name:
                self.user = name
                self.state = 'active'
                return 'welcome', name
            case 'active', {'op': 'add', 'value': int(value)} if value >= 0:
                self.items.append(value)
                return 'added', value
            case 'active', {'op': 'batch', 'values': [first, *rest]}:
                self.items.extend([first, *rest])
                return 'batch', len(rest) + 1
            case 'active', {'op': 'finish'}:
                self.state = 'closed'
                return 'total', sum(self.items)
            case _, {'op': 'reset'}:
                self.state = 'idle'
                self.items.clear()
                self.user = None
                return 'reset'
            case 'closed', _:
                return 'closed'
            case _, {'op': op, **extra}:
                return 'rejected', op, sorted(extra)
            case _:
                return 'malformed'

session = Session()
for event in ({'op': 'add', 'value': 4}, {'op': 'login', 'user': ''},
              {'op': 'login', 'user': 'Ada', 'extra': 1},
              {'op': 'add', 'value': -1}, {'op': 'add', 'value': True},
              {'op': 'batch', 'values': []}, {'op': 'batch', 'values': [2, 3]},
              {'op': 'finish'}, {'op': 'add', 'value': 9}, {'op': 'reset'}, None):
    print(event, session.handle(event), session.state, session.items[:])
