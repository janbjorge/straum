//! One test for text that is a run of digits, for every crate that reads
//! numbers from text.

/// Whether `text` has at least one character and every character is an
/// ASCII digit. An empty text, a sign and a Unicode digit are not.
pub fn is_digits_nonempty(text: &str) -> bool {
    if text.is_empty() {
        return false;
    }
    for byte in text.bytes() {
        if !byte.is_ascii_digit() {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::is_digits_nonempty;

    #[test]
    fn digits_pass() {
        assert!(is_digits_nonempty("0"));
        assert!(is_digits_nonempty("0123456789"));
    }

    #[test]
    fn empty_fails() {
        assert!(!is_digits_nonempty(""));
    }

    #[test]
    fn other_text_fails() {
        assert!(!is_digits_nonempty("1a"));
        assert!(!is_digits_nonempty("-1"));
        assert!(!is_digits_nonempty("1.5"));
        assert!(!is_digits_nonempty(" 1"));
    }

    #[test]
    fn unicode_digits_fail() {
        // Arabic-Indic and fullwidth digits.
        assert!(!is_digits_nonempty("\u{661}\u{662}"));
        assert!(!is_digits_nonempty("\u{ff11}"));
    }
}
