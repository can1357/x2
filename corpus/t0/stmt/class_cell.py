class C(Base):
    def method(self):
        return __class__, super()
    def nested(self):
        return lambda: __class__
