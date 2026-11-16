try:
    work()
except* (ValueError, TypeError) as group:
    report(group)
except* Other:
    recover()
else:
    success()
finally:
    cleanup()
