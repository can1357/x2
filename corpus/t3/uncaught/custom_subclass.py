# tier: 3
# features: uncaught
# expect: error: CustomError
class CustomError(ValueError): pass
print('before')
raise CustomError('custom')
