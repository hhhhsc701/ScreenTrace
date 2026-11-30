//! Clipboard newline conversion.

use super::*;

#[test]
fn pasted_text_uses_unix_newlines() {
    assert_eq!(unix_newlines("a\r\nb\rc\nd".to_owned()), "a\nb\nc\nd");
    assert_eq!(unix_newlines("plain".to_owned()), "plain");
}

#[test]
fn copied_text_uses_windows_newlines_without_doubling() {
    assert_eq!(windows_newlines("a\nb"), "a\r\nb");
    assert_eq!(windows_newlines("a\r\nb\rc"), "a\r\nb\r\nc");
}
