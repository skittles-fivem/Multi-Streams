//! Small rules about text that several places share.

/// White space as JavaScript has it (`\s` and `trim`), which the original's rules were written
/// with. Not U+0085, which a misread byte can be.
pub fn is_space(c: char) -> bool {
    c == '\u{FEFF}' || (c != '\u{85}' && c.is_whitespace())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn white_space_is_what_javascript_says_it_is() {
        for space in "\t\n\u{b}\u{c}\r \u{a0}\u{1680}\u{2000}\u{200a}\u{2028}\u{2029}\u{202f}\u{205f}\u{3000}\u{feff}".chars() {
            assert!(is_space(space), "{space:?}");
        }
        for other in "a_\0\u{85}\u{180e}\u{200b}\u{2060}".chars() {
            assert!(!is_space(other), "{other:?}");
        }
    }
}
