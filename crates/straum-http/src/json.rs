//! What the writers of JSON and of error text share. `quoted` writes a
//! string as a JSON string with its quotes, `quoted_or_null` writes null
//! where there is no string, and `cut` shortens a client's token.

/// How much of a client's token an error quotes before it cuts, as the
/// SQL walker of straum-notation quotes a construct.
const QUOTE_CHARACTERS: usize = 60;

/// `text` cut after [`QUOTE_CHARACTERS`] characters: a key or a number
/// of a body may be a mebibyte long, and an error quotes only its start.
pub(crate) fn cut(text: &str) -> String {
    match text.char_indices().nth(QUOTE_CHARACTERS) {
        Some((end, _)) => format!("{}...", &text[..end]),
        None => text.to_owned(),
    }
}

/// `text` as a JSON string, with its quotes.
pub(crate) fn quoted(text: &str) -> String {
    serde_json::to_string(text).expect("a str is a JSON string")
}

/// JSON's null, as a value Straum writes.
pub(crate) const NULL: &str = "null";

/// `text` as a JSON string with its quotes, or null when there is none.
pub(crate) fn quoted_or_null(text: Option<&str>) -> String {
    match text {
        Some(text) => quoted(text),
        None => NULL.to_owned(),
    }
}
