try:
    operation()
except* (ValueError, TypeError) as error:
    result = error
finally:
    cleanup()
