//! Oracle operations for immutable bytes methods.

use crate::registry::Registry;

/// Registers the complete binary-method vector vocabulary.
pub fn register(registry: &mut Registry) {
    for (operation, method) in [
        ("bytes.upper", "upper"), ("bytes.lower", "lower"), ("bytes.title", "title"),
        ("bytes.capitalize", "capitalize"), ("bytes.swapcase", "swapcase"),
        ("bytes.isalpha", "isalpha"), ("bytes.isdigit", "isdigit"),
        ("bytes.isalnum", "isalnum"), ("bytes.isspace", "isspace"),
        ("bytes.isupper", "isupper"), ("bytes.islower", "islower"),
        ("bytes.istitle", "istitle"), ("bytes.isascii", "isascii"),
    ] { registry.add_method(operation, 1, method); }
    registry.add_method("bytes.strip", 2, "strip");
    registry.add_method("bytes.lstrip", 2, "lstrip");
    registry.add_method("bytes.rstrip", 2, "rstrip");
    registry.add_method("bytes.split", 3, "split");
    registry.add_method("bytes.rsplit", 3, "rsplit");
    registry.add_method("bytes.splitlines", 2, "splitlines");
    registry.add_method("bytes.join", 2, "join");
    registry.add_method("bytes.partition", 2, "partition");
    registry.add_method("bytes.rpartition", 2, "rpartition");
    registry.add_method("bytes.find", 4, "find");
    registry.add_method("bytes.rfind", 4, "rfind");
    registry.add_method("bytes.index", 4, "index");
    registry.add_method("bytes.rindex", 4, "rindex");
    registry.add_method("bytes.count", 4, "count");
    registry.add_method("bytes.replace", 4, "replace");
    registry.add_method("bytes.startswith", 4, "startswith");
    registry.add_method("bytes.endswith", 4, "endswith");
    registry.add_method("bytes.center", 3, "center");
    registry.add_method("bytes.ljust", 3, "ljust");
    registry.add_method("bytes.rjust", 3, "rjust");
    registry.add_method("bytes.zfill", 2, "zfill");
    registry.add_method("bytes.expandtabs", 2, "expandtabs");
    registry.add_method("bytes.decode", 3, "decode");
}
