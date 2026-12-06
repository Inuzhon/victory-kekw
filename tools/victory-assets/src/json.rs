//! Just enough JSON to write an index: no parser, no dependencies.

/// A JSON string literal, quotes included.
pub fn string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// A JSON string or `null`.
pub fn opt(text: &Option<String>) -> String {
    text.as_deref().map_or("null".to_owned(), string)
}

/// One `"key": value` of an object whose fields are written in order.
pub fn field(key: &str, value: &str) -> String {
    format!("{}: {}", string(key), value)
}
