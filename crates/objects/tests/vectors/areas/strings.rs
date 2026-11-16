//! Unicode string method vector operations; formatting is registered by its owner.

use crate::registry::Registry;

/// Register the complete string-method vector area except `str.format`.
pub fn register(registry: &mut Registry) {
    for (operation, method, arity) in [
        ("str.upper", "upper", 1), ("str.lower", "lower", 1),
        ("str.title", "title", 1), ("str.capitalize", "capitalize", 1),
        ("str.swapcase", "swapcase", 1), ("str.casefold", "casefold", 1),
        ("str.isalpha", "isalpha", 1), ("str.isdigit", "isdigit", 1),
        ("str.isalnum", "isalnum", 1), ("str.isspace", "isspace", 1),
        ("str.isupper", "isupper", 1), ("str.islower", "islower", 1),
        ("str.istitle", "istitle", 1), ("str.isascii", "isascii", 1),
        ("str.isdecimal", "isdecimal", 1), ("str.isnumeric", "isnumeric", 1),
        ("str.isidentifier", "isidentifier", 1), ("str.isprintable", "isprintable", 1),
        ("str.strip", "strip", 2), ("str.lstrip", "lstrip", 2), ("str.rstrip", "rstrip", 2),
        ("str.split", "split", 3), ("str.rsplit", "rsplit", 3), ("str.splitlines", "splitlines", 2),
        ("str.join", "join", 2), ("str.partition", "partition", 2), ("str.rpartition", "rpartition", 2),
        ("str.find", "find", 4), ("str.rfind", "rfind", 4),
        ("str.index", "index", 4), ("str.rindex", "rindex", 4), ("str.count", "count", 4),
        ("str.replace", "replace", 4), ("str.startswith", "startswith", 4), ("str.endswith", "endswith", 4),
        ("str.center", "center", 3), ("str.ljust", "ljust", 3), ("str.rjust", "rjust", 3),
        ("str.zfill", "zfill", 2), ("str.expandtabs", "expandtabs", 2), ("str.encode", "encode", 3),
    ] { registry.add_method(operation, arity, method); }
}
