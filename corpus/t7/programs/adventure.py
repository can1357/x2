# tier: 7
# features: program, classes, state_machine, set
# expect: stdout
class Game:
    def __init__(self):
        self.room = 'hall'
        self.inventory = set()
        self.items = {'hall': ['key'], 'garden': ['coin'], 'vault': ['crown']}
        self.exits = {'hall': {'east': 'garden', 'north': 'vault'},
                      'garden': {'west': 'hall'}, 'vault': {'south': 'hall'}}
        self.unlocked = False

    def command(self, text):
        parts = text.split()
        if not parts:
            return 'empty'
        verb, *args = parts
        if verb == 'take' and len(args) == 1:
            item = args[0]
            if item not in self.items[self.room]:
                return 'absent'
            self.items[self.room].remove(item)
            self.inventory.add(item)
            return 'taken ' + item
        if verb == 'unlock':
            if 'key' not in self.inventory:
                return 'need key'
            self.unlocked = True
            self.inventory.remove('key')
            return 'unlocked'
        if verb == 'go' and len(args) == 1:
            destination = self.exits[self.room].get(args[0])
            if destination is None:
                return 'no exit'
            if destination == 'vault' and not self.unlocked:
                return 'locked'
            self.room = destination
            return 'entered ' + destination
        return 'unknown'

game = Game()
for command in ('', 'unlock', 'go north', 'take key', 'take key', 'go east',
                'take coin', 'go west', 'unlock', 'go north', 'take crown',
                'go east', 'dance'):
    print(repr(command), game.command(command), game.room, sorted(game.inventory))
print('rooms', game.items, 'won', 'crown' in game.inventory)
