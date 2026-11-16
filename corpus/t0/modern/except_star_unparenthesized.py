try:
    operation()
except* ValueError, TypeError:
    recover()
except* LookupError:
    fallback()
