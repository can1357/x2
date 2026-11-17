# Inside try even within a function body.
def load():
    try:
        lazy import json
    except ImportError:
        pass
