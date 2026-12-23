//! XML 1.0 character-data escaping, shared by every XML document this crate builds
//! (`content_directory.rs`'s Browse/Search responses, `descriptor.rs`'s device/service descriptions)
//! -- both used to carry their own, identical copy of this with nothing to stop them drifting apart.

/// Escape the five characters XML text/attribute content cannot carry literally. Applied to every
/// piece of caller-supplied text (titles, IDs, URLs, friendly names) before it goes anywhere near a
/// tag boundary -- a title containing `&` or `<` is real, ordinary data (a Blu-ray title with
/// "Ampersand & Friends"), not something to reject. Anything the Char production forbids outright
/// (see [`is_xml_legal_char`]) becomes the Unicode replacement character instead.
pub(crate) fn escape_xml(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other if is_xml_legal_char(other) => out.push(other),
            // XML 1.0's Char production forbids raw control bytes like BEL (0x07). Such bytes are
            // legal in Unix filenames (mangled rips, bad encodings) and would otherwise pass straight
            // through into the generated document, making it not well-formed.
            _ => out.push('\u{FFFD}'),
        }
    }
    out
}

/// Whether `c` is legal in XML 1.0 character data per the Char production:
/// `#x9 | #xA | #xD | [#x20-#xD7FF] | [#xE000-#xFFFD] | [#x10000-#x10FFFF]`.
pub(crate) fn is_xml_legal_char(c: char) -> bool {
    matches!(c,
        '\u{9}' | '\u{A}' | '\u{D}'
        | '\u{20}'..='\u{D7FF}'
        | '\u{E000}'..='\u{FFFD}'
        | '\u{10000}'..='\u{10FFFF}'
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_five_predefined_entities_are_escaped() {
        assert_eq!(
            escape_xml("<a & b> \"c\" 'd'"),
            "&lt;a &amp; b&gt; &quot;c&quot; &apos;d&apos;"
        );
    }

    #[test]
    fn a_raw_control_byte_illegal_in_xml_1_0_becomes_the_replacement_character() {
        assert_eq!(escape_xml("a\u{7}b"), "a\u{FFFD}b", "BEL is not legal XML character data");
    }

    #[test]
    fn ordinary_text_including_non_ascii_passes_through_unchanged() {
        assert_eq!(escape_xml("Café — 日本語"), "Café — 日本語");
    }

    #[test]
    fn is_xml_legal_char_matches_the_char_production_boundaries() {
        assert!(is_xml_legal_char('\u{9}'));
        assert!(is_xml_legal_char('\u{20}'));
        assert!(is_xml_legal_char('\u{D7FF}'));
        assert!(is_xml_legal_char('\u{E000}'));
        assert!(is_xml_legal_char('\u{FFFD}'));
        assert!(is_xml_legal_char('\u{10000}'));
        assert!(!is_xml_legal_char('\u{7}'), "BEL is a forbidden control character");
        assert!(
            !is_xml_legal_char('\u{FFFE}'),
            "FFFE is a noncharacter, excluded even though it sits inside the BMP range"
        );
    }
}
