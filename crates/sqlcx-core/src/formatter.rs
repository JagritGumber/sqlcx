//! Deterministic SQL query canonicalizer and formatter.
//!
//! Canonicalizes SQL query files (`-- name: QueryName :cmd`) while preserving
//! all `-- name:` headers, `-- @param` / `-- @enum` / `-- @json` annotations,
//! regular SQL comments, string literals, quoted identifiers, and dialect
//! placeholders (`$1`, `?`, `@name`, `sqlc.arg`, `sqlc.narg`, `sqlc.slice`).
//!
//! Formatting is strictly deterministic and idempotent:
//! `format_sql_file(&format_sql_file(src)) == format_sql_file(src)`.

use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

static NAME_HEADER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^--\s*name:\s*(\w+)\s+:(one|many|execresult|exec|batchexec)\s*$").unwrap()
});

static PARAM_ANN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^--\s*@param\s+\$(\d+)\s+(\w+)\s*$").unwrap());

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct FormatFileResult {
    pub path: String,
    pub changed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct FormatReport {
    pub check: bool,
    pub checked_files: usize,
    pub changed_files: usize,
    pub files: Vec<FormatFileResult>,
}

impl FormatReport {
    pub fn format_human(&self) -> String {
        let mut out = String::new();
        for f in &self.files {
            if f.changed {
                if self.check {
                    out.push_str(&format!("would reformat {}\n", f.path));
                } else {
                    out.push_str(&format!("formatted {}\n", f.path));
                }
            }
        }
        if self.changed_files == 0 {
            out.push_str(&format!(
                "All {} SQL file(s) are properly formatted.\n",
                self.checked_files
            ));
        } else if self.check {
            out.push_str(&format!(
                "{} of {} SQL file(s) need formatting.\n",
                self.changed_files, self.checked_files
            ));
        } else {
            out.push_str(&format!(
                "Formatted {} of {} SQL file(s).\n",
                self.changed_files, self.checked_files
            ));
        }
        out
    }
}

// ── Tokenizer ────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
enum TokenKind {
    Word,
    StringLit,
    QuotedIdent,
    Placeholder,
    SqlcMacro,
    Number,
    LParen,
    RParen,
    Comma,
    Semicolon,
    Dot,
    TypeCast,
    Star,
    Operator,
    LineComment,
    BlockComment,
}

#[derive(Debug, Clone)]
struct Token {
    kind: TokenKind,
    text: String,
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn match_sqlc_macro(sql: &str, pos: usize) -> Option<(usize, String)> {
    let bytes = sql.as_bytes();
    if pos > 0 && is_ident_byte(bytes[pos - 1]) {
        return None;
    }
    let (canonical, head_len) =
        if pos + 10 <= bytes.len() && bytes[pos..pos + 10].eq_ignore_ascii_case(b"sqlc.slice") {
            ("sqlc.slice", 10)
        } else if pos + 9 <= bytes.len() && bytes[pos..pos + 9].eq_ignore_ascii_case(b"sqlc.narg") {
            ("sqlc.narg", 9)
        } else if pos + 8 <= bytes.len() && bytes[pos..pos + 8].eq_ignore_ascii_case(b"sqlc.arg") {
            ("sqlc.arg", 8)
        } else {
            return None;
        };

    let mut i = pos + head_len;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if bytes.get(i) != Some(&b'(') {
        return None;
    }
    let open = i;
    i += 1;
    while i < bytes.len() && bytes[i] != b')' {
        if matches!(bytes[i], b'\'' | b'"') {
            let q = bytes[i];
            i += 1;
            while i < bytes.len() && bytes[i] != q {
                i += 1;
            }
            if i < bytes.len() {
                i += 1;
            }
        } else {
            i += 1;
        }
    }
    if bytes.get(i) != Some(&b')') {
        return None;
    }
    let arg = sql[open + 1..i].trim();
    Some((i + 1, format!("{canonical}({arg})")))
}

fn tokenize_sql(sql: &str) -> Vec<Token> {
    let bytes = sql.as_bytes();
    let mut tokens = Vec::new();
    let mut i = 0usize;

    while i < bytes.len() {
        let b = bytes[i];

        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }

        // Line comment
        if b == b'-' && bytes.get(i + 1) == Some(&b'-') {
            let start = i;
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            tokens.push(Token {
                kind: TokenKind::LineComment,
                text: sql[start..i].trim_end().to_string(),
            });
            continue;
        }

        // Block comment
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            let start = i;
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            tokens.push(Token {
                kind: TokenKind::BlockComment,
                text: sql[start..i].to_string(),
            });
            continue;
        }

        // Single-quoted string literal
        if b == b'\'' {
            let start = i;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\'' {
                    if bytes.get(i + 1) == Some(&b'\'') {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            tokens.push(Token {
                kind: TokenKind::StringLit,
                text: sql[start..i].to_string(),
            });
            continue;
        }

        // Double-quoted or backtick-quoted identifier
        if b == b'"' || b == b'`' {
            let start = i;
            let q = b;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == q {
                    if bytes.get(i + 1) == Some(&q) {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            tokens.push(Token {
                kind: TokenKind::QuotedIdent,
                text: sql[start..i].to_string(),
            });
            continue;
        }

        // Bracket-quoted identifier
        if b == b'[' {
            let start = i;
            i += 1;
            while i < bytes.len() && bytes[i] != b']' {
                i += 1;
            }
            if i < bytes.len() {
                i += 1;
            }
            tokens.push(Token {
                kind: TokenKind::QuotedIdent,
                text: sql[start..i].to_string(),
            });
            continue;
        }

        // sqlc.arg / sqlc.narg / sqlc.slice
        if let Some((end, text)) = match_sqlc_macro(sql, i) {
            tokens.push(Token {
                kind: TokenKind::SqlcMacro,
                text,
            });
            i = end;
            continue;
        }

        // Postgres $N placeholder
        if b == b'$' && bytes.get(i + 1).is_some_and(|d| d.is_ascii_digit()) {
            let start = i;
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            tokens.push(Token {
                kind: TokenKind::Placeholder,
                text: sql[start..i].to_string(),
            });
            continue;
        }

        // @name placeholder (not @@var or @>)
        if b == b'@'
            && (i == 0 || (!is_ident_byte(bytes[i - 1]) && bytes[i - 1] != b'@'))
            && bytes.get(i + 1).is_some_and(|c| is_ident_start(*c))
        {
            let start = i;
            i += 2;
            while i < bytes.len() && is_ident_byte(bytes[i]) {
                i += 1;
            }
            tokens.push(Token {
                kind: TokenKind::Placeholder,
                text: sql[start..i].to_string(),
            });
            continue;
        }

        // MySQL @@system_var
        if b == b'@' && bytes.get(i + 1) == Some(&b'@') {
            let start = i;
            i += 2;
            while i < bytes.len() && is_ident_byte(bytes[i]) {
                i += 1;
            }
            tokens.push(Token {
                kind: TokenKind::Word,
                text: sql[start..i].to_string(),
            });
            continue;
        }

        // Positional `?` (or `?1`)
        if b == b'?' {
            let start = i;
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            tokens.push(Token {
                kind: TokenKind::Placeholder,
                text: sql[start..i].to_string(),
            });
            continue;
        }

        // Numeric literal
        if b.is_ascii_digit() {
            let start = i;
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
                i += 1;
            }
            tokens.push(Token {
                kind: TokenKind::Number,
                text: sql[start..i].to_string(),
            });
            continue;
        }

        // Word (keyword or identifier)
        if is_ident_start(b) {
            let start = i;
            i += 1;
            while i < bytes.len() && is_ident_byte(bytes[i]) {
                i += 1;
            }
            tokens.push(Token {
                kind: TokenKind::Word,
                text: sql[start..i].to_string(),
            });
            continue;
        }

        // Multi-char operators
        if i + 2 < bytes.len() && matches!(&bytes[i..i + 3], b"->>" | b"#>>") {
            tokens.push(Token {
                kind: TokenKind::Operator,
                text: sql[i..i + 3].to_string(),
            });
            i += 3;
            continue;
        }
        if i + 1 < bytes.len() {
            match &bytes[i..i + 2] {
                b"::" => {
                    tokens.push(Token {
                        kind: TokenKind::TypeCast,
                        text: "::".to_string(),
                    });
                    i += 2;
                    continue;
                }
                b"!=" | b"<>" | b"<=" | b">=" | b"||" | b"@>" | b"<@" | b"->" | b"#>" | b"?|"
                | b"?&" => {
                    tokens.push(Token {
                        kind: TokenKind::Operator,
                        text: sql[i..i + 2].to_string(),
                    });
                    i += 2;
                    continue;
                }
                _ => {}
            }
        }

        // Single-char tokens
        let ch = sql[i..].chars().next().unwrap();
        let kind = match ch {
            '(' => TokenKind::LParen,
            ')' => TokenKind::RParen,
            ',' => TokenKind::Comma,
            ';' => TokenKind::Semicolon,
            '.' => TokenKind::Dot,
            '*' => TokenKind::Star,
            _ => TokenKind::Operator,
        };
        tokens.push(Token {
            kind,
            text: ch.to_string(),
        });
        i += ch.len_utf8();
    }

    tokens
}

// ── Keyword tables ───────────────────────────────────────────────────────────

const SQL_UPPER_KEYWORDS: &[&str] = &[
    "ALL",
    "AND",
    "ANY",
    "AS",
    "ASC",
    "BETWEEN",
    "BY",
    "CASE",
    "CAST",
    "COALESCE",
    "CONFLICT",
    "CROSS",
    "CURRENT_DATE",
    "CURRENT_TIME",
    "CURRENT_TIMESTAMP",
    "DEFAULT",
    "DELETE",
    "DESC",
    "DISTINCT",
    "DO",
    "DUPLICATE",
    "ELSE",
    "END",
    "EXCEPT",
    "EXCLUDED",
    "EXISTS",
    "FALSE",
    "FETCH",
    "FILTER",
    "FIRST",
    "FROM",
    "FULL",
    "GROUP",
    "HAVING",
    "IGNORE",
    "ILIKE",
    "IN",
    "INNER",
    "INSERT",
    "INTERSECT",
    "INTO",
    "IS",
    "JOIN",
    "KEY",
    "LAST",
    "LEFT",
    "LIKE",
    "LIMIT",
    "NEXT",
    "NOT",
    "NOTHING",
    "NULL",
    "NULLS",
    "OFFSET",
    "ON",
    "ONLY",
    "OR",
    "ORDER",
    "OUTER",
    "OVER",
    "PARTITION",
    "RECURSIVE",
    "REPLACE",
    "RETURNING",
    "RIGHT",
    "ROWS",
    "SELECT",
    "SET",
    "SOME",
    "THEN",
    "TRUE",
    "UNION",
    "UPDATE",
    "USING",
    "VALUES",
    "WHEN",
    "WHERE",
    "WITH",
];

/// Keywords that should have a space before an immediately following `(`.
const SPACE_BEFORE_LPAREN_KEYWORDS: &[&str] = &[
    "AND",
    "AS",
    "BETWEEN",
    "CASE",
    "CONFLICT",
    "DISTINCT",
    "ELSE",
    "EXISTS",
    "FROM",
    "HAVING",
    "IN",
    "INTO",
    "JOIN",
    "NOT",
    "ON",
    "OR",
    "OVER",
    "RETURNING",
    "SELECT",
    "SET",
    "THEN",
    "USING",
    "VALUES",
    "WHEN",
    "WHERE",
];

/// SQL functions uppercased only when immediately followed by `(`.
const SQL_UPPER_FUNCTIONS: &[&str] = &[
    "AVG",
    "BOOL_AND",
    "BOOL_OR",
    "COUNT",
    "DENSE_RANK",
    "FIRST_VALUE",
    "JSON_AGG",
    "JSONB_AGG",
    "LAG",
    "LAST_VALUE",
    "LEAD",
    "LOWER",
    "MAX",
    "MIN",
    "NOW",
    "NULLIF",
    "RANK",
    "ROW_NUMBER",
    "STRING_AGG",
    "SUM",
    "UPPER",
];

fn is_upper_function(word: &str) -> bool {
    let upper = word.to_ascii_uppercase();
    SQL_UPPER_FUNCTIONS.contains(&upper.as_str())
}

fn is_upper_keyword(word: &str) -> bool {
    let upper = word.to_ascii_uppercase();
    SQL_UPPER_KEYWORDS.contains(&upper.as_str())
}

fn is_space_before_lparen(word: &str) -> bool {
    let upper = word.to_ascii_uppercase();
    SPACE_BEFORE_LPAREN_KEYWORDS.contains(&upper.as_str())
}

fn is_word_ci(tok: Option<&Token>, kw: &str) -> bool {
    tok.is_some_and(|t| t.kind == TokenKind::Word && t.text.eq_ignore_ascii_case(kw))
}

fn starts_clause_break(tokens: &[Token], idx: usize) -> bool {
    let tok = &tokens[idx];
    if tok.kind != TokenKind::Word {
        return false;
    }
    let upper = tok.text.to_ascii_uppercase();
    let prev = if idx > 0 {
        Some(&tokens[idx - 1])
    } else {
        None
    };
    let next = tokens.get(idx + 1);

    match upper.as_str() {
        "FROM" => !is_word_ci(prev, "DELETE") && !is_word_ci(prev, "DISTINCT"),
        "WHERE" | "HAVING" | "LIMIT" | "RETURNING" | "VALUES" | "UNION" | "INTERSECT"
        | "EXCEPT" => true,
        "GROUP" | "ORDER" => is_word_ci(next, "BY"),
        "SET" => !is_word_ci(prev, "UPDATE"),
        "INNER" | "LEFT" | "RIGHT" | "FULL" | "CROSS" => {
            is_word_ci(next, "JOIN") || is_word_ci(next, "OUTER")
        }
        "JOIN" => {
            !is_word_ci(prev, "INNER")
                && !is_word_ci(prev, "LEFT")
                && !is_word_ci(prev, "RIGHT")
                && !is_word_ci(prev, "FULL")
                && !is_word_ci(prev, "CROSS")
                && !is_word_ci(prev, "OUTER")
        }
        "ON" => is_word_ci(next, "CONFLICT") || is_word_ci(next, "DUPLICATE"),
        "DO" => is_word_ci(next, "UPDATE") || is_word_ci(next, "NOTHING"),
        "SELECT" => {
            // Break SELECT onto its own line after UNION / UNION ALL / INTERSECT / EXCEPT / CTE `)`
            matches!(prev.map(|p| p.kind.clone()), Some(TokenKind::RParen))
                || is_word_ci(prev, "UNION")
                || is_word_ci(prev, "ALL")
                || is_word_ci(prev, "INTERSECT")
                || is_word_ci(prev, "EXCEPT")
        }
        _ => false,
    }
}

/// Canonicalize and format a single SQL query statement deterministically.
pub fn format_sql_statement(sql: &str) -> String {
    let tokens = tokenize_sql(sql);
    if tokens.is_empty() {
        return String::new();
    }

    let mut out = String::with_capacity(sql.len() + 16);
    let mut depth = 0i32;
    let mut in_where_or_having = false;
    let mut pending_between_and = false;
    let mut prev_kind: Option<TokenKind> = None;
    let mut prev_word: Option<String> = None;

    for (i, tok) in tokens.iter().enumerate() {
        if tok.kind == TokenKind::Semicolon {
            out.push(';');
            prev_kind = Some(TokenKind::Semicolon);
            prev_word = None;
            continue;
        }

        if tok.kind == TokenKind::LineComment {
            if !out.is_empty() && !out.ends_with('\n') {
                out.push(' ');
            }
            out.push_str(&tok.text);
            out.push('\n');
            prev_kind = Some(TokenKind::LineComment);
            prev_word = None;
            continue;
        }

        if tok.kind == TokenKind::BlockComment {
            if !out.is_empty() && !out.ends_with('\n') && !out.ends_with('(') {
                out.push(' ');
            }
            out.push_str(&tok.text);
            prev_kind = Some(TokenKind::BlockComment);
            prev_word = None;
            continue;
        }

        // Decide canonical token text (uppercase SQL keywords unless right after `.` or `::`)
        let is_qualified_member = matches!(prev_kind, Some(TokenKind::Dot));
        let is_type_cast_rhs = matches!(prev_kind, Some(TokenKind::TypeCast));
        let next_is_lparen = tokens
            .get(i + 1)
            .is_some_and(|t| t.kind == TokenKind::LParen);
        let rendered = if tok.kind == TokenKind::Word
            && !is_qualified_member
            && !is_type_cast_rhs
            && (is_upper_keyword(&tok.text) || (next_is_lparen && is_upper_function(&tok.text)))
        {
            tok.text.to_ascii_uppercase()
        } else {
            tok.text.clone()
        };

        // Track WHERE/HAVING clause and BETWEEN ... AND state at depth 0
        if depth == 0 && tok.kind == TokenKind::Word {
            let upper = tok.text.to_ascii_uppercase();
            if matches!(upper.as_str(), "WHERE" | "HAVING") {
                in_where_or_having = true;
                pending_between_and = false;
            } else if matches!(
                upper.as_str(),
                "GROUP"
                    | "ORDER"
                    | "LIMIT"
                    | "OFFSET"
                    | "RETURNING"
                    | "UNION"
                    | "INTERSECT"
                    | "EXCEPT"
                    | "ON"
                    | "DO"
            ) {
                in_where_or_having = false;
                pending_between_and = false;
            } else if upper == "BETWEEN" {
                pending_between_and = true;
            }
        }

        // Determine leading newline / indentation / spacing
        let at_line_start = out.is_empty() || out.ends_with('\n');
        let is_clause_break = depth == 0 && !at_line_start && starts_clause_break(&tokens, i);
        let is_where_bool_break = depth == 0
            && in_where_or_having
            && !at_line_start
            && tok.kind == TokenKind::Word
            && (tok.text.eq_ignore_ascii_case("AND") || tok.text.eq_ignore_ascii_case("OR"))
            && !(tok.text.eq_ignore_ascii_case("AND") && pending_between_and);

        if tok.kind == TokenKind::Word
            && tok.text.eq_ignore_ascii_case("AND")
            && pending_between_and
        {
            pending_between_and = false;
        }

        if is_clause_break {
            out.push('\n');
        } else if is_where_bool_break {
            out.push_str("\n  ");
        } else if !at_line_start {
            let needs_space = match tok.kind {
                TokenKind::Comma | TokenKind::RParen | TokenKind::Dot | TokenKind::TypeCast => {
                    false
                }
                TokenKind::LParen => match prev_kind {
                    Some(TokenKind::Word) => {
                        let is_insert_col_list = (i >= 2 && is_word_ci(tokens.get(i - 2), "INTO"))
                            || (i >= 4
                                && tokens.get(i - 2).is_some_and(|t| t.kind == TokenKind::Dot)
                                && is_word_ci(tokens.get(i - 4), "INTO"));
                        is_insert_col_list
                            || prev_word.as_deref().is_some_and(is_space_before_lparen)
                    }
                    Some(TokenKind::LParen | TokenKind::Dot) => false,
                    _ => true,
                },
                TokenKind::Star => !matches!(prev_kind, Some(TokenKind::LParen | TokenKind::Dot)),
                _ => match prev_kind {
                    Some(TokenKind::LParen | TokenKind::Dot | TokenKind::TypeCast) => false,
                    // Unary minus right after `(`, `,`, or an operator
                    Some(TokenKind::Operator) if prev_word.as_deref() == Some("-") => {
                        let prev2 = if i >= 2 {
                            Some(&tokens[i - 2].kind)
                        } else {
                            None
                        };
                        !matches!(
                            prev2,
                            None | Some(
                                TokenKind::LParen
                                    | TokenKind::Comma
                                    | TokenKind::Operator
                                    | TokenKind::Word
                            )
                        )
                    }
                    _ => true,
                },
            };
            if needs_space {
                out.push(' ');
            }
        }

        match tok.kind {
            TokenKind::LParen => depth += 1,
            TokenKind::RParen => depth = (depth - 1).max(0),
            _ => {}
        }

        out.push_str(&rendered);
        prev_kind = Some(tok.kind.clone());
        prev_word = if tok.kind == TokenKind::Word || tok.kind == TokenKind::Operator {
            Some(rendered)
        } else {
            None
        };
    }

    let trimmed = out.trim_end();
    if trimmed.is_empty() {
        String::new()
    } else if trimmed.ends_with(';') {
        trimmed.to_string()
    } else {
        format!("{trimmed};")
    }
}

fn canonicalize_comment_line(line: &str) -> String {
    let trimmed = line.trim();
    if let Some(cap) = NAME_HEADER_RE.captures(trimmed) {
        return format!("-- name: {} :{}", &cap[1], cap[2].to_ascii_lowercase());
    }
    if let Some(cap) = PARAM_ANN_RE.captures(trimmed) {
        return format!("-- @param ${} {}", &cap[1], &cap[2]);
    }
    trimmed.to_string()
}

fn is_query_file(source: &str) -> bool {
    source
        .lines()
        .any(|line| NAME_HEADER_RE.is_match(line.trim()))
}

/// Deterministically format a SQL file.
///
/// - For query files containing `-- name: <Query> :<cmd>` blocks: canonicalizes
///   `-- name:` and `-- @param` headers, preserves all comments cleanly, and
///   canonicalizes each SQL query statement with a single blank line between blocks.
/// - For non-query SQL files (e.g. schema DDL): normalizes line endings, trims
///   trailing whitespace, collapses runs of >1 blank line, and ensures a single
///   trailing newline so formatting is always safe and idempotent.
pub fn format_sql_file(source: &str) -> String {
    let normalized = source.replace("\r\n", "\n").replace('\r', "\n");

    if !is_query_file(&normalized) {
        let mut out_lines: Vec<String> = Vec::new();
        let mut blank_run = 0usize;
        for line in normalized.lines() {
            let trimmed_end = line.trim_end();
            if trimmed_end.is_empty() {
                if !out_lines.is_empty() && blank_run == 0 {
                    out_lines.push(String::new());
                }
                blank_run += 1;
            } else {
                blank_run = 0;
                out_lines.push(trimmed_end.to_string());
            }
        }
        while out_lines.last().is_some_and(|l| l.is_empty()) {
            out_lines.pop();
        }
        if out_lines.is_empty() {
            return String::new();
        }
        return format!("{}\n", out_lines.join("\n"));
    }

    struct RawBlock {
        leading_comments: Vec<String>,
        sql_lines: Vec<String>,
    }

    let mut file_preamble: Vec<String> = Vec::new();
    let mut blocks: Vec<RawBlock> = Vec::new();
    let mut pending_comments: Vec<String> = Vec::new();
    let mut current: Option<RawBlock> = None;
    let mut saw_blank_since_comment = false;

    for raw_line in normalized.lines() {
        let trimmed = raw_line.trim();

        if trimmed.is_empty() {
            if current.is_none() && !pending_comments.is_empty() {
                // Comments separated by a blank line before the first query stay as file preamble
                if blocks.is_empty() && file_preamble.is_empty() {
                    file_preamble.append(&mut pending_comments);
                } else {
                    saw_blank_since_comment = true;
                }
            }
            continue;
        }

        if NAME_HEADER_RE.is_match(trimmed) {
            if let Some(block) = current.take() {
                blocks.push(block);
            }
            let mut comments = std::mem::take(&mut pending_comments);
            comments.push(canonicalize_comment_line(trimmed));
            saw_blank_since_comment = false;
            current = Some(RawBlock {
                leading_comments: comments,
                sql_lines: Vec::new(),
            });
            continue;
        }

        if trimmed.starts_with("--") {
            let canon = canonicalize_comment_line(trimmed);
            if let Some(ref mut block) = current {
                if block.sql_lines.is_empty() {
                    block.leading_comments.push(canon);
                } else {
                    // Comment inside/after a query body stays attached to its SQL or starts next block
                    pending_comments.push(canon);
                }
            } else {
                if saw_blank_since_comment && !pending_comments.is_empty() {
                    // Keep distinct comment groups clean
                    pending_comments.push(String::new());
                    saw_blank_since_comment = false;
                }
                pending_comments.push(canon);
            }
            continue;
        }

        if let Some(ref mut block) = current {
            if !pending_comments.is_empty() {
                for c in pending_comments.drain(..) {
                    block.sql_lines.push(c);
                }
            }
            block.sql_lines.push(raw_line.trim_end().to_string());
        } else {
            // Non-comment SQL before first `-- name:` block
            file_preamble.push(raw_line.trim_end().to_string());
        }
    }

    if let Some(block) = current {
        blocks.push(block);
    }

    let mut rendered_sections: Vec<String> = Vec::new();
    if !file_preamble.is_empty() {
        rendered_sections.push(file_preamble.join("\n"));
    }

    for block in blocks {
        let mut section = String::new();
        for c in &block.leading_comments {
            section.push_str(c);
            section.push('\n');
        }
        let raw_sql = block.sql_lines.join("\n");
        let formatted_sql = format_sql_statement(&raw_sql);
        if !formatted_sql.is_empty() {
            section.push_str(&formatted_sql);
        } else {
            // Trim trailing newline if block has only comments
            section = section.trim_end().to_string();
        }
        rendered_sections.push(section);
    }

    if !pending_comments.is_empty() {
        rendered_sections.push(pending_comments.join("\n"));
    }

    if rendered_sections.is_empty() {
        return String::new();
    }

    format!("{}\n", rendered_sections.join("\n\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::DatabaseParser;
    use crate::parser::postgres::PostgresParser;

    #[test]
    fn canonicalizes_query_headers_annotations_and_clauses_idempotently() {
        let messy = r#"
-- File header comment

--   name:   SearchUsers   :MANY
--   @param   $1   min_id
select   u.id,u.email,o.slug as org_slug
from   users u
left   join orgs o on o.id=u.org_id
where u.id >= $1 and (sqlc.narg( 'email' ) is null or u.email = sqlc.narg('email'))
and u.created_at between $2 and $3
order by u.id desc
limit   10;


-- name:  UpsertUser   :one
insert into users (name,email) values (@name,@email)
on conflict (email) do update set name = excluded.name
returning id, name, email
"#;
        let formatted = format_sql_file(messy);
        let expected = "\
-- File header comment

-- name: SearchUsers :many
-- @param $1 min_id
SELECT u.id, u.email, o.slug AS org_slug
FROM users u
LEFT JOIN orgs o ON o.id = u.org_id
WHERE u.id >= $1
  AND (sqlc.narg('email') IS NULL OR u.email = sqlc.narg('email'))
  AND u.created_at BETWEEN $2 AND $3
ORDER BY u.id DESC
LIMIT 10;

-- name: UpsertUser :one
INSERT INTO users (name, email)
VALUES (@name, @email)
ON CONFLICT (email)
DO UPDATE SET name = EXCLUDED.name
RETURNING id, name, email;
";
        assert_eq!(formatted, expected);

        // Strictly idempotent
        assert_eq!(format_sql_file(&formatted), formatted);
    }

    #[test]
    fn preserves_string_literals_quoted_idents_and_sqlc_macros() {
        let input = r#"-- name: GetSpecial :many
select "from", 'select where and', count(*), id::text from users where id in (SQLC.SLICE('ids')) and email = 'a@b.com';
"#;
        let formatted = format_sql_file(input);
        assert!(formatted.contains("\"from\""), "{formatted}");
        assert!(formatted.contains("'select where and'"), "{formatted}");
        assert!(formatted.contains("COUNT(*)"), "{formatted}");
        assert!(formatted.contains("id::text"), "{formatted}");
        assert!(formatted.contains("sqlc.slice('ids')"), "{formatted}");
        assert!(formatted.contains("'a@b.com'"), "{formatted}");
        assert_eq!(format_sql_file(&formatted), formatted);
    }

    #[test]
    fn preserves_query_semantics_across_formatting() {
        let schema = include_str!("../../../tests/fixtures/schema.sql");
        let queries_raw = include_str!("../../../tests/fixtures/queries/users.sql");
        let formatted = format_sql_file(queries_raw);
        assert_eq!(format_sql_file(&formatted), formatted);

        let parser = PostgresParser::new();
        let (tables, enums) = parser.parse_schema(schema).unwrap();
        let before = parser
            .parse_queries(queries_raw, &tables, &enums, "users.sql")
            .unwrap();
        let after = parser
            .parse_queries(&formatted, &tables, &enums, "users.sql")
            .unwrap();
        assert_eq!(before.len(), after.len());
        for (a, b) in before.iter().zip(after.iter()) {
            assert_eq!(a.name, b.name);
            assert_eq!(a.command, b.command);
            assert_eq!(a.params.len(), b.params.len());
            assert_eq!(a.returns.len(), b.returns.len());
            for (pa, pb) in a.params.iter().zip(b.params.iter()) {
                assert_eq!(pa.name, pb.name);
                assert_eq!(pa.sql_type.normalized, pb.sql_type.normalized);
                assert_eq!(pa.nullable, pb.nullable);
            }
        }
    }

    #[test]
    fn handles_schema_ddl_cleanly_and_idempotently() {
        let ddl = "CREATE TABLE users (\r\n  id SERIAL PRIMARY KEY,   \r\n  name TEXT NOT NULL\r\n);\r\n\r\n\r\nCREATE TABLE posts (\r\n  id SERIAL PRIMARY KEY\r\n);\r\n";
        let formatted = format_sql_file(ddl);
        assert!(!formatted.contains('\r'));
        assert!(!formatted.contains("   \n"));
        assert!(!formatted.contains("\n\n\n"));
        assert!(formatted.ends_with('\n'));
        assert_eq!(format_sql_file(&formatted), formatted);
    }
}
