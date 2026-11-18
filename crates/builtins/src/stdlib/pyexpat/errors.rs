//! Expat error codes, their `XML_ERROR_*` names and messages (expat 2.8.1).

/// `XML_ERROR_NO_MEMORY`.
pub(super) const NO_MEMORY: u8 = 1;
/// `XML_ERROR_SYNTAX`.
pub(super) const SYNTAX: u8 = 2;
/// `XML_ERROR_NO_ELEMENTS`.
pub(super) const NO_ELEMENTS: u8 = 3;
/// `XML_ERROR_INVALID_TOKEN`.
pub(super) const INVALID_TOKEN: u8 = 4;
/// `XML_ERROR_UNCLOSED_TOKEN`.
pub(super) const UNCLOSED_TOKEN: u8 = 5;
/// `XML_ERROR_PARTIAL_CHAR`.
pub(super) const PARTIAL_CHAR: u8 = 6;
/// `XML_ERROR_TAG_MISMATCH`.
pub(super) const TAG_MISMATCH: u8 = 7;
/// `XML_ERROR_DUPLICATE_ATTRIBUTE`.
pub(super) const DUPLICATE_ATTRIBUTE: u8 = 8;
/// `XML_ERROR_JUNK_AFTER_DOC_ELEMENT`.
pub(super) const JUNK_AFTER_DOC_ELEMENT: u8 = 9;
/// `XML_ERROR_PARAM_ENTITY_REF`.
pub(super) const PARAM_ENTITY_REF: u8 = 10;
/// `XML_ERROR_UNDEFINED_ENTITY`.
pub(super) const UNDEFINED_ENTITY: u8 = 11;
/// `XML_ERROR_RECURSIVE_ENTITY_REF`.
pub(super) const RECURSIVE_ENTITY_REF: u8 = 12;
/// `XML_ERROR_ASYNC_ENTITY`.
pub(super) const ASYNC_ENTITY: u8 = 13;
/// `XML_ERROR_BAD_CHAR_REF`.
pub(super) const BAD_CHAR_REF: u8 = 14;
/// `XML_ERROR_BINARY_ENTITY_REF`.
pub(super) const BINARY_ENTITY_REF: u8 = 15;
/// `XML_ERROR_ATTRIBUTE_EXTERNAL_ENTITY_REF`.
pub(super) const ATTRIBUTE_EXTERNAL_ENTITY_REF: u8 = 16;
/// `XML_ERROR_MISPLACED_XML_PI`.
pub(super) const MISPLACED_XML_PI: u8 = 17;
/// `XML_ERROR_UNKNOWN_ENCODING`.
pub(super) const UNKNOWN_ENCODING: u8 = 18;
/// `XML_ERROR_INCORRECT_ENCODING`.
pub(super) const INCORRECT_ENCODING: u8 = 19;
/// `XML_ERROR_UNCLOSED_CDATA_SECTION`.
pub(super) const UNCLOSED_CDATA_SECTION: u8 = 20;
/// `XML_ERROR_EXTERNAL_ENTITY_HANDLING`.
pub(super) const EXTERNAL_ENTITY_HANDLING: u8 = 21;
/// `XML_ERROR_NOT_STANDALONE`.
pub(super) const NOT_STANDALONE: u8 = 22;
/// `XML_ERROR_CANT_CHANGE_FEATURE_ONCE_PARSING`.
pub(super) const CANT_CHANGE_FEATURE_ONCE_PARSING: u8 = 26;
/// `XML_ERROR_UNBOUND_PREFIX`.
pub(super) const UNBOUND_PREFIX: u8 = 27;
/// `XML_ERROR_UNDECLARING_PREFIX`.
pub(super) const UNDECLARING_PREFIX: u8 = 28;
/// `XML_ERROR_XML_DECL`.
pub(super) const XML_DECL: u8 = 30;
/// `XML_ERROR_TEXT_DECL`.
pub(super) const TEXT_DECL: u8 = 31;
/// `XML_ERROR_PUBLICID`.
pub(super) const PUBLICID: u8 = 32;
/// `XML_ERROR_ABORTED`.
pub(super) const ABORTED: u8 = 35;
/// `XML_ERROR_FINISHED`.
pub(super) const FINISHED: u8 = 36;
/// `XML_ERROR_RESERVED_PREFIX_XML`.
pub(super) const RESERVED_PREFIX_XML: u8 = 38;
/// `XML_ERROR_RESERVED_PREFIX_XMLNS`.
pub(super) const RESERVED_PREFIX_XMLNS: u8 = 39;
/// `XML_ERROR_RESERVED_NAMESPACE_URI`.
pub(super) const RESERVED_NAMESPACE_URI: u8 = 40;
/// `XML_ERROR_INVALID_ARGUMENT`.
pub(super) const INVALID_ARGUMENT: u8 = 41;
/// `XML_ERROR_AMPLIFICATION_LIMIT_BREACH`.
pub(super) const AMPLIFICATION_LIMIT_BREACH: u8 = 43;

/// `(XML_ERROR_* name, message)` by code; index 0 is unused.
pub(super) static ERRORS: &[(&str, &str)] = &[
    ("", ""),
    ("XML_ERROR_NO_MEMORY", "out of memory"),
    ("XML_ERROR_SYNTAX", "syntax error"),
    ("XML_ERROR_NO_ELEMENTS", "no element found"),
    ("XML_ERROR_INVALID_TOKEN", "not well-formed (invalid token)"),
    ("XML_ERROR_UNCLOSED_TOKEN", "unclosed token"),
    ("XML_ERROR_PARTIAL_CHAR", "partial character"),
    ("XML_ERROR_TAG_MISMATCH", "mismatched tag"),
    ("XML_ERROR_DUPLICATE_ATTRIBUTE", "duplicate attribute"),
    (
        "XML_ERROR_JUNK_AFTER_DOC_ELEMENT",
        "junk after document element",
    ),
    (
        "XML_ERROR_PARAM_ENTITY_REF",
        "illegal parameter entity reference",
    ),
    ("XML_ERROR_UNDEFINED_ENTITY", "undefined entity"),
    (
        "XML_ERROR_RECURSIVE_ENTITY_REF",
        "recursive entity reference",
    ),
    ("XML_ERROR_ASYNC_ENTITY", "asynchronous entity"),
    (
        "XML_ERROR_BAD_CHAR_REF",
        "reference to invalid character number",
    ),
    ("XML_ERROR_BINARY_ENTITY_REF", "reference to binary entity"),
    (
        "XML_ERROR_ATTRIBUTE_EXTERNAL_ENTITY_REF",
        "reference to external entity in attribute",
    ),
    (
        "XML_ERROR_MISPLACED_XML_PI",
        "XML or text declaration not at start of entity",
    ),
    ("XML_ERROR_UNKNOWN_ENCODING", "unknown encoding"),
    (
        "XML_ERROR_INCORRECT_ENCODING",
        "encoding specified in XML declaration is incorrect",
    ),
    ("XML_ERROR_UNCLOSED_CDATA_SECTION", "unclosed CDATA section"),
    (
        "XML_ERROR_EXTERNAL_ENTITY_HANDLING",
        "error in processing external entity reference",
    ),
    ("XML_ERROR_NOT_STANDALONE", "document is not standalone"),
    (
        "XML_ERROR_UNEXPECTED_STATE",
        "unexpected parser state - please send a bug report",
    ),
    (
        "XML_ERROR_ENTITY_DECLARED_IN_PE",
        "entity declared in parameter entity",
    ),
    (
        "XML_ERROR_FEATURE_REQUIRES_XML_DTD",
        "requested feature requires XML_DTD support in Expat",
    ),
    (
        "XML_ERROR_CANT_CHANGE_FEATURE_ONCE_PARSING",
        "cannot change setting once parsing has begun",
    ),
    ("XML_ERROR_UNBOUND_PREFIX", "unbound prefix"),
    ("XML_ERROR_UNDECLARING_PREFIX", "must not undeclare prefix"),
    (
        "XML_ERROR_INCOMPLETE_PE",
        "incomplete markup in parameter entity",
    ),
    ("XML_ERROR_XML_DECL", "XML declaration not well-formed"),
    ("XML_ERROR_TEXT_DECL", "text declaration not well-formed"),
    ("XML_ERROR_PUBLICID", "illegal character(s) in public id"),
    ("XML_ERROR_SUSPENDED", "parser suspended"),
    ("XML_ERROR_NOT_SUSPENDED", "parser not suspended"),
    ("XML_ERROR_ABORTED", "parsing aborted"),
    ("XML_ERROR_FINISHED", "parsing finished"),
    (
        "XML_ERROR_SUSPEND_PE",
        "cannot suspend in external parameter entity",
    ),
    (
        "XML_ERROR_RESERVED_PREFIX_XML",
        "reserved prefix (xml) must not be undeclared or bound to another namespace name",
    ),
    (
        "XML_ERROR_RESERVED_PREFIX_XMLNS",
        "reserved prefix (xmlns) must not be declared or undeclared",
    ),
    (
        "XML_ERROR_RESERVED_NAMESPACE_URI",
        "prefix must not be bound to one of the reserved namespace names",
    ),
    ("XML_ERROR_INVALID_ARGUMENT", "invalid argument"),
    (
        "XML_ERROR_NO_BUFFER",
        "a successful prior call to function XML_GetBuffer is required",
    ),
    (
        "XML_ERROR_AMPLIFICATION_LIMIT_BREACH",
        "limit on input amplification factor (from DTD and entities) breached",
    ),
    ("XML_ERROR_NOT_STARTED", "parser not started"),
];

/// The message of `code`, if it is one.
pub(super) fn message(code: u8) -> Option<&'static str> {
    ERRORS
        .get(usize::from(code))
        .filter(|_| code != 0)
        .map(|entry| entry.1)
}
