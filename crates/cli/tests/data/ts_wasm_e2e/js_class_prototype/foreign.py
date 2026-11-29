class Meta(type):
    @property
    def prototype(cls):
        return cls.visible

    @prototype.setter
    def prototype(cls, value):
        cls.visible = value

class Foreign(metaclass=Meta):
    visible = 41
