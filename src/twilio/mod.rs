pub mod audio;
pub mod dtmf;
pub mod messages;
pub mod signature;

/// Escape text for use inside a TwiML attribute or element.
pub fn xml_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::xml_escape;

    #[test]
    fn escapes_the_characters_that_would_break_twiml() {
        assert_eq!(
            xml_escape(r#"Ask "Tom & Jerry" <now>, it's urgent"#),
            "Ask &quot;Tom &amp; Jerry&quot; &lt;now&gt;, it&apos;s urgent"
        );
    }
}
