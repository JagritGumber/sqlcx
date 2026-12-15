// Escape a SQL string for embedding as a TS string literal (JSON.stringify equivalent).
pub fn json_stringify(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| format!("\"{s}\""))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_quotes_newlines_and_control_chars() {
        assert_eq!(
            json_stringify("SELECT \"a\"\nWHERE x = '\0'"),
            "\"SELECT \\\"a\\\"\\nWHERE x = '\\u0000'\""
        );
    }
}
