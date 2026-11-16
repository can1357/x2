try:
    operation()
except (ValueError, TypeError) as error:
    result = error
else:
    result = None
