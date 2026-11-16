def function(source):
    if (first := source) and (second := first):
        return first, second
    return (third := source) or third
result = function
