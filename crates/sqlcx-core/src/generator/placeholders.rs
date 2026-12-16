//! Shared, comment- and quote-aware SQL placeholder rewriting for codegen drivers.
//!
//! Safely preserves placeholders that appear inside:
//! - Single-quoted SQL string literals (`'...'`, including `''` escaped quotes)
//! - Double-quoted SQL identifiers (`"..."`, including `""` escaped quotes)
//! - Single-line SQL comments (`-- ...`)
//! - Block SQL comments (`/* ... */`)

use crate::ir::{ParamDef, QueryDef};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PositionalPlaceholderStyle {
    /// Emit `?` (MySQL / SQLite / database/sql / sqlx / mysql2 / better-sqlite3 / sqlite3)
    QuestionMark,
    /// Emit `%s` and escape literal `%` as `%%` (mysql-connector-python)
    PercentS,
}

/// Rewrite `$N` and `?` placeholders into `style`, returning `(rewritten_sql, occurrence_indices)`
/// where `occurrence_indices` lists the 1-based parameter index of every placeholder in exact
/// SQL document order.
pub fn rewrite_positional_placeholders(
    sql: &str,
    style: PositionalPlaceholderStyle,
) -> (String, Vec<u32>) {
    let mut out = String::with_capacity(sql.len());
    let mut indices = Vec::new();
    let mut chars = sql.chars().peekable();
    let mut in_single_quote = false;
    let mut in_double_quote = false;
    let mut in_line_comment = false;
    let mut in_block_comment = false;
    let escape_percent = style == PositionalPlaceholderStyle::PercentS;

    while let Some(c) = chars.next() {
        if in_line_comment {
            if escape_percent && c == '%' {
                out.push_str("%%");
            } else {
                out.push(c);
            }
            if c == '\n' {
                in_line_comment = false;
            }
            continue;
        }

        if in_block_comment {
            if c == '*' && chars.peek() == Some(&'/') {
                out.push(c);
                out.push(chars.next().unwrap());
                in_block_comment = false;
            } else if escape_percent && c == '%' {
                out.push_str("%%");
            } else {
                out.push(c);
            }
            continue;
        }

        if in_single_quote {
            if c == '\'' {
                if chars.peek() == Some(&'\'') {
                    out.push(c);
                    out.push(chars.next().unwrap());
                    continue;
                }
                in_single_quote = false;
                out.push(c);
            } else if escape_percent && c == '%' {
                out.push_str("%%");
            } else {
                out.push(c);
            }
            continue;
        }

        if in_double_quote {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    out.push(c);
                    out.push(chars.next().unwrap());
                    continue;
                }
                in_double_quote = false;
                out.push(c);
            } else if escape_percent && c == '%' {
                out.push_str("%%");
            } else {
                out.push(c);
            }
            continue;
        }

        // Start of comment or quoted literal/identifier
        if c == '-' && chars.peek() == Some(&'-') {
            out.push(c);
            out.push(chars.next().unwrap());
            in_line_comment = true;
            continue;
        }
        if c == '/' && chars.peek() == Some(&'*') {
            out.push(c);
            out.push(chars.next().unwrap());
            in_block_comment = true;
            continue;
        }
        if c == '\'' {
            in_single_quote = true;
            out.push(c);
            continue;
        }
        if c == '"' {
            in_double_quote = true;
            out.push(c);
            continue;
        }

        if escape_percent && c == '%' {
            out.push_str("%%");
        } else if c == '$' && chars.peek().is_some_and(|ch| ch.is_ascii_digit()) {
            let mut num_str = String::new();
            while chars.peek().is_some_and(|ch| ch.is_ascii_digit()) {
                num_str.push(chars.next().unwrap());
            }
            indices.push(num_str.parse::<u32>().unwrap_or(0));
            match style {
                PositionalPlaceholderStyle::QuestionMark => out.push('?'),
                PositionalPlaceholderStyle::PercentS => out.push_str("%s"),
            }
        } else if c == '?' {
            indices.push(indices.len() as u32 + 1);
            match style {
                PositionalPlaceholderStyle::QuestionMark => out.push('?'),
                PositionalPlaceholderStyle::PercentS => out.push_str("%s"),
            }
        } else {
            out.push(c);
        }
    }

    (out, indices)
}

/// Rewrite `$N` placeholders into psycopg named `%(name)s` placeholders,
/// escaping literal `%` to `%%` and skipping strings, double-quoted identifiers,
/// and SQL comments.
pub fn rewrite_named_psycopg(sql: &str, params: &[ParamDef]) -> String {
    let mut out = String::with_capacity(sql.len());
    let mut chars = sql.chars().peekable();
    let mut in_single_quote = false;
    let mut in_double_quote = false;
    let mut in_line_comment = false;
    let mut in_block_comment = false;

    while let Some(c) = chars.next() {
        if in_line_comment {
            if c == '%' {
                out.push_str("%%");
            } else {
                out.push(c);
            }
            if c == '\n' {
                in_line_comment = false;
            }
            continue;
        }
        if in_block_comment {
            if c == '*' && chars.peek() == Some(&'/') {
                out.push(c);
                out.push(chars.next().unwrap());
                in_block_comment = false;
            } else if c == '%' {
                out.push_str("%%");
            } else {
                out.push(c);
            }
            continue;
        }
        if in_single_quote {
            if c == '\'' {
                if chars.peek() == Some(&'\'') {
                    out.push(c);
                    out.push(chars.next().unwrap());
                    continue;
                }
                in_single_quote = false;
                out.push(c);
            } else if c == '%' {
                out.push_str("%%");
            } else {
                out.push(c);
            }
            continue;
        }
        if in_double_quote {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    out.push(c);
                    out.push(chars.next().unwrap());
                    continue;
                }
                in_double_quote = false;
                out.push(c);
            } else if c == '%' {
                out.push_str("%%");
            } else {
                out.push(c);
            }
            continue;
        }

        if c == '-' && chars.peek() == Some(&'-') {
            out.push(c);
            out.push(chars.next().unwrap());
            in_line_comment = true;
            continue;
        }
        if c == '/' && chars.peek() == Some(&'*') {
            out.push(c);
            out.push(chars.next().unwrap());
            in_block_comment = true;
            continue;
        }
        if c == '\'' {
            in_single_quote = true;
            out.push(c);
            continue;
        }
        if c == '"' {
            in_double_quote = true;
            out.push(c);
            continue;
        }

        if c == '%' {
            out.push_str("%%");
        } else if c == '$' && chars.peek().is_some_and(|ch| ch.is_ascii_digit()) {
            let mut num_str = String::new();
            while chars.peek().is_some_and(|ch| ch.is_ascii_digit()) {
                num_str.push(chars.next().unwrap());
            }
            let idx: u32 = num_str.parse().unwrap_or(0);
            let name = params
                .iter()
                .find(|p| p.index == idx)
                .map(|p| p.name.as_str())
                .unwrap_or("unknown");
            out.push_str(&format!("%({name})s"));
        } else {
            out.push(c);
        }
    }

    out
}

/// A parsed `sqlc.slice('name')` / `sqlc.slice("name")` / `sqlc.slice(name)` occurrence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqlcSliceMatch {
    pub start: usize,
    pub end: usize,
    pub name: String,
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Rewrite placeholders for a [`QueryDef`] using `query.param_occurrences` when present
/// (for deduplicated named parameters in `?` / `%s` dialects).
pub fn rewrite_query_positional_placeholders(
    query: &QueryDef,
    style: PositionalPlaceholderStyle,
) -> (String, Vec<u32>) {
    let (rewritten, raw_indices) = rewrite_positional_placeholders(&query.sql, style);
    if !query.param_occurrences.is_empty() && query.param_occurrences.len() == raw_indices.len() {
        (rewritten, query.param_occurrences.clone())
    } else {
        (rewritten, raw_indices)
    }
}

/// Try matching `sqlc.slice('name')`, `sqlc.slice("name")`, or `sqlc.slice(name)`
/// at byte offset `pos` in `sql`. Returns `(end_offset, name)` on match.
pub(crate) fn match_sqlc_slice_at(sql: &str, pos: usize) -> Option<(usize, String)> {
    let bytes = sql.as_bytes();
    if pos > 0 && is_ident_byte(bytes[pos - 1]) {
        return None;
    }
    let head = b"sqlc.slice";
    if pos + head.len() > bytes.len() || !bytes[pos..pos + head.len()].eq_ignore_ascii_case(head) {
        return None;
    }
    let mut i = pos + head.len();
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if bytes.get(i) != Some(&b'(') {
        return None;
    }
    i += 1;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if i >= bytes.len() {
        return None;
    }

    let name = if matches!(bytes[i], b'\'' | b'"') {
        let quote = bytes[i];
        i += 1;
        let name_start = i;
        while i < bytes.len() && bytes[i] != quote {
            i += 1;
        }
        if i >= bytes.len() || i == name_start {
            return None;
        }
        let s = sql[name_start..i].trim().to_string();
        i += 1;
        s
    } else {
        let name_start = i;
        while i < bytes.len() && is_ident_byte(bytes[i]) {
            i += 1;
        }
        if i == name_start {
            return None;
        }
        sql[name_start..i].to_string()
    };

    if name.is_empty() {
        return None;
    }
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if bytes.get(i) != Some(&b')') {
        return None;
    }
    Some((i + 1, name))
}

/// Extract all `sqlc.slice(...)` occurrences outside SQL string literals,
/// double-quoted identifiers, and comments.
pub fn extract_sqlc_slices(sql: &str) -> Vec<SqlcSliceMatch> {
    let mut matches = Vec::new();
    let bytes = sql.as_bytes();
    let mut i = 0usize;
    let mut in_single_quote = false;
    let mut in_double_quote = false;
    let mut in_line_comment = false;
    let mut in_block_comment = false;

    while i < bytes.len() {
        let b = bytes[i];
        if in_line_comment {
            if b == b'\n' {
                in_line_comment = false;
            }
            i += 1;
            continue;
        }
        if in_block_comment {
            if b == b'*' && bytes.get(i + 1) == Some(&b'/') {
                in_block_comment = false;
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        if in_single_quote {
            if b == b'\'' {
                if bytes.get(i + 1) == Some(&b'\'') {
                    i += 2;
                    continue;
                }
                in_single_quote = false;
            }
            i += 1;
            continue;
        }
        if in_double_quote {
            if b == b'"' {
                if bytes.get(i + 1) == Some(&b'"') {
                    i += 2;
                    continue;
                }
                in_double_quote = false;
            }
            i += 1;
            continue;
        }

        if b == b'-' && bytes.get(i + 1) == Some(&b'-') {
            in_line_comment = true;
            i += 2;
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            in_block_comment = true;
            i += 2;
            continue;
        }
        if b == b'\'' {
            in_single_quote = true;
            i += 1;
            continue;
        }
        if b == b'"' {
            in_double_quote = true;
            i += 1;
            continue;
        }

        if let Some((end, name)) = match_sqlc_slice_at(sql, i) {
            matches.push(SqlcSliceMatch {
                start: i,
                end,
                name,
            });
            i = end;
            continue;
        }

        i += 1;
    }

    matches
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SqlToken {
    Literal(String),
    ScalarParam(u32),
    SliceParam { index: u32, name: String },
}

/// Returns true if any parameter in the query is a `sqlc.slice(...)` parameter.
pub fn query_has_slice_params(params: &[ParamDef]) -> bool {
    params.iter().any(|p| p.is_slice)
}

/// Tokenize a SQL query into literal segments, scalar placeholders (`$N` or `?`),
/// and `sqlc.slice(...)` expansions while respecting strings, quoted identifiers,
/// and SQL comments.
pub fn tokenize_sql_params(sql: &str, params: &[ParamDef]) -> Vec<SqlToken> {
    tokenize_sql_params_with_occurrences(sql, params, &[])
}

/// Tokenize a [`QueryDef`] into literal segments, scalar placeholders, and slices,
/// honoring `query.param_occurrences` for deduplicated named parameters.
pub fn tokenize_query_params(query: &QueryDef) -> Vec<SqlToken> {
    tokenize_sql_params_with_occurrences(&query.sql, &query.params, &query.param_occurrences)
}

fn tokenize_sql_params_with_occurrences(
    sql: &str,
    params: &[ParamDef],
    param_occurrences: &[u32],
) -> Vec<SqlToken> {
    let mut tokens: Vec<SqlToken> = Vec::new();
    let mut literal = String::new();
    let bytes = sql.as_bytes();
    let mut i = 0usize;
    let mut positional_idx = 0u32;
    let mut qmark_cursor = 0usize;
    let mut in_single_quote = false;
    let mut in_double_quote = false;
    let mut in_line_comment = false;
    let mut in_block_comment = false;

    let flush_literal = |lit: &mut String, out: &mut Vec<SqlToken>| {
        if !lit.is_empty() {
            out.push(SqlToken::Literal(std::mem::take(lit)));
        }
    };

    while i < bytes.len() {
        let ch = sql[i..].chars().next().unwrap();
        let ch_len = ch.len_utf8();

        if in_line_comment {
            literal.push(ch);
            if ch == '\n' {
                in_line_comment = false;
            }
            i += ch_len;
            continue;
        }
        if in_block_comment {
            if ch == '*' && bytes.get(i + 1) == Some(&b'/') {
                literal.push_str("*/");
                in_block_comment = false;
                i += 2;
                continue;
            }
            literal.push(ch);
            i += ch_len;
            continue;
        }
        if in_single_quote {
            if ch == '\'' {
                if bytes.get(i + 1) == Some(&b'\'') {
                    literal.push_str("''");
                    i += 2;
                    continue;
                }
                in_single_quote = false;
            }
            literal.push(ch);
            i += ch_len;
            continue;
        }
        if in_double_quote {
            if ch == '"' {
                if bytes.get(i + 1) == Some(&b'"') {
                    literal.push_str("\"\"");
                    i += 2;
                    continue;
                }
                in_double_quote = false;
            }
            literal.push(ch);
            i += ch_len;
            continue;
        }

        if ch == '-' && bytes.get(i + 1) == Some(&b'-') {
            literal.push_str("--");
            in_line_comment = true;
            i += 2;
            continue;
        }
        if ch == '/' && bytes.get(i + 1) == Some(&b'*') {
            literal.push_str("/*");
            in_block_comment = true;
            i += 2;
            continue;
        }
        if ch == '\'' {
            literal.push(ch);
            in_single_quote = true;
            i += ch_len;
            continue;
        }
        if ch == '"' {
            literal.push(ch);
            in_double_quote = true;
            i += ch_len;
            continue;
        }

        if let Some((end, slice_name)) = match_sqlc_slice_at(sql, i) {
            flush_literal(&mut literal, &mut tokens);
            positional_idx += 1;
            let matched_param = params
                .iter()
                .find(|p| p.is_slice && p.name.eq_ignore_ascii_case(&slice_name))
                .or_else(|| params.iter().find(|p| p.index == positional_idx));
            let index = matched_param.map(|p| p.index).unwrap_or(positional_idx);
            let name = matched_param.map(|p| p.name.clone()).unwrap_or(slice_name);
            tokens.push(SqlToken::SliceParam { index, name });
            i = end;
            continue;
        }

        if ch == '$' && bytes.get(i + 1).is_some_and(|b| b.is_ascii_digit()) {
            flush_literal(&mut literal, &mut tokens);
            let mut j = i + 1;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            let idx = sql[i + 1..j].parse::<u32>().unwrap_or(0);
            tokens.push(SqlToken::ScalarParam(idx));
            i = j;
            continue;
        }

        if ch == '?' {
            flush_literal(&mut literal, &mut tokens);
            positional_idx += 1;
            let idx = if let Some(&mapped) = param_occurrences.get(qmark_cursor) {
                mapped
            } else {
                positional_idx
            };
            qmark_cursor += 1;
            tokens.push(SqlToken::ScalarParam(idx));
            i += 1;
            continue;
        }

        literal.push(ch);
        i += ch_len;
    }

    flush_literal(&mut literal, &mut tokens);
    tokens
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skips_strings_quoted_identifiers_and_comments() {
        let sql = "SELECT \"price$1\", 'cost $2?' /* ignore $3 */ FROM t WHERE a = $2 AND b = $1 -- tail $4\nAND c = $1";
        let (rewritten, indices) =
            rewrite_positional_placeholders(sql, PositionalPlaceholderStyle::QuestionMark);
        assert_eq!(
            rewritten,
            "SELECT \"price$1\", 'cost $2?' /* ignore $3 */ FROM t WHERE a = ? AND b = ? -- tail $4\nAND c = ?"
        );
        assert_eq!(indices, vec![2, 1, 1]);
    }

    #[test]
    fn percent_s_style_escapes_percent_everywhere_and_rewrites_qmarks() {
        let sql = "SELECT \"pct%1\" FROM t WHERE name LIKE '%foo%' AND a = ? AND b = ?";
        let (rewritten, indices) =
            rewrite_positional_placeholders(sql, PositionalPlaceholderStyle::PercentS);
        assert_eq!(
            rewritten,
            "SELECT \"pct%%1\" FROM t WHERE name LIKE '%%foo%%' AND a = %s AND b = %s"
        );
        assert_eq!(indices, vec![1, 2]);
    }

    #[test]
    fn batchexec_emits_typed_batch_helpers_across_all_languages() {
        use crate::config::TargetConfig;
        use crate::generator::resolve_language;
        use crate::ir::SqlcxIR;
        use crate::parser::DatabaseParser;
        use crate::parser::postgres::PostgresParser;
        use std::collections::HashMap;

        let schema = r#"
CREATE TABLE audit_events (
  id SERIAL PRIMARY KEY,
  "type" TEXT NOT NULL,
  "from" TEXT NOT NULL,
  score INTEGER NOT NULL
);
"#;
        let queries_sql = r#"
-- name: InsertAuditEvents :batchexec
INSERT INTO audit_events ("type", "from", score) VALUES ($1, $2, $3);
"#;
        let parser = PostgresParser::new();
        let (tables, enums) = parser.parse_schema(schema).unwrap();
        let queries = parser
            .parse_queries(queries_sql, &tables, &enums, "queries/audit.sql")
            .unwrap();
        let ir = SqlcxIR {
            tables,
            queries,
            enums,
        };

        // TypeScript (better-sqlite3 prepares once + loops)
        let ts_files = resolve_language("typescript", "typebox", "better-sqlite3")
            .unwrap()
            .generate(
                &ir,
                &TargetConfig {
                    language: "typescript".to_string(),
                    out: "./out".to_string(),
                    schema: "typebox".to_string(),
                    driver: "better-sqlite3".to_string(),
                    overrides: HashMap::new(),
                },
            )
            .unwrap();
        let ts_q = &ts_files
            .iter()
            .find(|f| f.path == "audit.queries.ts")
            .unwrap()
            .content;
        assert!(
            ts_q.contains("batch: readonly InsertAuditEventsParams[]"),
            "{ts_q}"
        );
        assert!(
            ts_q.contains("const stmt = db.prepare(insertAuditEventsSql);"),
            "{ts_q}"
        );
        assert!(
            ts_q.contains("stmt.run(params.type, params.from, params.score);"),
            "{ts_q}"
        );

        // Python (psycopg uses executemany with escaped field)
        let py_files = resolve_language("python", "pydantic", "psycopg")
            .unwrap()
            .generate(
                &ir,
                &TargetConfig {
                    language: "python".to_string(),
                    out: "./out".to_string(),
                    schema: "pydantic".to_string(),
                    driver: "psycopg".to_string(),
                    overrides: HashMap::new(),
                },
            )
            .unwrap();
        let py_q = &py_files
            .iter()
            .find(|f| f.path == "audit_queries.py")
            .unwrap()
            .content;
        assert!(
            py_q.contains("batch: list[InsertAuditEventsParams]"),
            "{py_q}"
        );
        assert!(
            py_q.contains("cur.executemany(INSERT_AUDIT_EVENTS_SQL"),
            "{py_q}"
        );
        assert!(py_q.contains("\"from\": params.from_"), "{py_q}");

        // Go (database-sql-mysql rewrites to ? and loops over typed Params slice)
        let go_files = resolve_language("go", "structs", "database-sql-mysql")
            .unwrap()
            .generate(
                &ir,
                &TargetConfig {
                    language: "go".to_string(),
                    out: "./out".to_string(),
                    schema: "structs".to_string(),
                    driver: "database-sql-mysql".to_string(),
                    overrides: HashMap::new(),
                },
            )
            .unwrap();
        let go_q = &go_files
            .iter()
            .find(|f| f.path == "audit.queries.go")
            .unwrap()
            .content;
        assert!(
            go_q.contains("type InsertAuditEventsParams struct"),
            "{go_q}"
        );
        assert!(
            go_q.contains(
                "InsertAuditEvents(ctx context.Context, batch []InsertAuditEventsParams) error"
            ),
            "{go_q}"
        );
        assert!(
            go_q.contains(
                "ExecContext(ctx, insertAuditEventsSQL, item.Type, item.From, item.Score)"
            ),
            "{go_q}"
        );

        // Rust (sqlx emits Params struct with r#type and borrows &item.r#type in batch loop)
        let rs_files = resolve_language("rust", "serde", "sqlx")
            .unwrap()
            .generate(
                &ir,
                &TargetConfig {
                    language: "rust".to_string(),
                    out: "./out".to_string(),
                    schema: "serde".to_string(),
                    driver: "sqlx".to_string(),
                    overrides: HashMap::new(),
                },
            )
            .unwrap();
        let rs_q = &rs_files
            .iter()
            .find(|f| f.path == "audit_queries.rs")
            .unwrap()
            .content;
        assert!(
            rs_q.contains("pub struct InsertAuditEventsParams"),
            "{rs_q}"
        );
        assert!(rs_q.contains("pub r#type: String,"), "{rs_q}");
        assert!(
            rs_q.contains("pub async fn insert_audit_events(pool: &sqlx::PgPool, batch: &[InsertAuditEventsParams])"),
            "{rs_q}"
        );
        assert!(rs_q.contains(".bind(&item.r#type)"), "{rs_q}");
    }

    #[test]
    fn array_any_and_sqlc_slice_emit_across_ts_rust_python_and_go() {
        use crate::config::TargetConfig;
        use crate::generator::resolve_language;
        use crate::ir::SqlcxIR;
        use crate::parser::DatabaseParser;
        use crate::parser::postgres::PostgresParser;
        use std::collections::HashMap;

        let schema = r#"
CREATE TABLE users (
  id SERIAL PRIMARY KEY,
  name TEXT NOT NULL,
  email TEXT NOT NULL,
  tags TEXT[]
);
"#;
        let queries_sql = r#"
-- name: ListUsersByIdArray :many
SELECT id, name FROM users WHERE id = ANY($1) AND $2 = ANY(tags);

-- name: ListUsersByIdSlice :many
SELECT id, name FROM users WHERE id IN (sqlc.slice('ids')) AND name = $1;
"#;
        let parser = PostgresParser::new();
        let (tables, enums) = parser.parse_schema(schema).unwrap();
        let queries = parser
            .parse_queries(queries_sql, &tables, &enums, "queries/users.sql")
            .unwrap();
        let ir = SqlcxIR {
            tables,
            queries,
            enums,
        };

        // TypeScript (pg)
        let ts_files = resolve_language("typescript", "typebox", "pg")
            .unwrap()
            .generate(
                &ir,
                &TargetConfig {
                    language: "typescript".to_string(),
                    out: "./out".to_string(),
                    schema: "typebox".to_string(),
                    driver: "pg".to_string(),
                    overrides: HashMap::new(),
                },
            )
            .unwrap();
        let ts_q = &ts_files
            .iter()
            .find(|f| f.path == "users.queries.ts")
            .unwrap()
            .content;
        assert!(ts_q.contains("id: number[];"), "{ts_q}");
        assert!(ts_q.contains("tags: string;"), "{ts_q}");
        assert!(ts_q.contains("ids: number[];"), "{ts_q}");
        assert!(ts_q.contains("params.ids.map((v) =>"), "{ts_q}");
        assert!(
            ts_q.contains("const querySql = sqlParts.join(\"\");"),
            "{ts_q}"
        );

        // Rust (sqlx + tokio-postgres)
        let rs_sqlx = resolve_language("rust", "serde", "sqlx")
            .unwrap()
            .generate(
                &ir,
                &TargetConfig {
                    language: "rust".to_string(),
                    out: "./out".to_string(),
                    schema: "serde".to_string(),
                    driver: "sqlx".to_string(),
                    overrides: HashMap::new(),
                },
            )
            .unwrap();
        let rs_sqlx_q = &rs_sqlx
            .iter()
            .find(|f| f.path == "users_queries.rs")
            .unwrap()
            .content;
        assert!(
            rs_sqlx_q.contains(
                "pub async fn list_users_by_id_array(pool: &sqlx::PgPool, id: &[i32], tags: &str)"
            ),
            "{rs_sqlx_q}"
        );
        assert!(
            rs_sqlx_q.contains(
                "pub async fn list_users_by_id_slice(pool: &sqlx::PgPool, name: &str, ids: &[i32])"
            ),
            "{rs_sqlx_q}"
        );
        assert!(
            rs_sqlx_q.contains("sqlx::QueryBuilder<sqlx::Postgres>"),
            "{rs_sqlx_q}"
        );
        assert!(rs_sqlx_q.contains("separated.push_bind(v);"), "{rs_sqlx_q}");

        let rs_tp = resolve_language("rust", "serde", "tokio-postgres")
            .unwrap()
            .generate(
                &ir,
                &TargetConfig {
                    language: "rust".to_string(),
                    out: "./out".to_string(),
                    schema: "serde".to_string(),
                    driver: "tokio-postgres".to_string(),
                    overrides: HashMap::new(),
                },
            )
            .unwrap();
        let rs_tp_q = &rs_tp
            .iter()
            .find(|f| f.path == "users_queries.rs")
            .unwrap()
            .content;
        assert!(rs_tp_q.contains("id: &[i32], tags: &str"), "{rs_tp_q}");
        assert!(
            rs_tp_q.contains("for (idx, v) in ids.iter().enumerate()"),
            "{rs_tp_q}"
        );

        // Python (psycopg + asyncpg)
        let py_files = resolve_language("python", "pydantic", "psycopg")
            .unwrap()
            .generate(
                &ir,
                &TargetConfig {
                    language: "python".to_string(),
                    out: "./out".to_string(),
                    schema: "pydantic".to_string(),
                    driver: "psycopg".to_string(),
                    overrides: HashMap::new(),
                },
            )
            .unwrap();
        let py_q = &py_files
            .iter()
            .find(|f| f.path == "users_queries.py")
            .unwrap()
            .content;
        assert!(py_q.contains("id: list[int]"), "{py_q}");
        assert!(py_q.contains("tags: str"), "{py_q}");
        assert!(py_q.contains("ids: list[int]"), "{py_q}");
        assert!(py_q.contains("values.extend(params.ids)"), "{py_q}");

        let py_async = resolve_language("python", "pydantic", "asyncpg")
            .unwrap()
            .generate(
                &ir,
                &TargetConfig {
                    language: "python".to_string(),
                    out: "./out".to_string(),
                    schema: "pydantic".to_string(),
                    driver: "asyncpg".to_string(),
                    overrides: HashMap::new(),
                },
            )
            .unwrap();
        let py_async_q = &py_async
            .iter()
            .find(|f| f.path == "users_queries.py")
            .unwrap()
            .content;
        assert!(
            py_async_q.contains("conn.fetch(sql, *values)"),
            "{py_async_q}"
        );

        // Go (pgx + database-sql-mysql)
        let go_files = resolve_language("go", "structs", "pgx")
            .unwrap()
            .generate(
                &ir,
                &TargetConfig {
                    language: "go".to_string(),
                    out: "./out".to_string(),
                    schema: "structs".to_string(),
                    driver: "pgx".to_string(),
                    overrides: HashMap::new(),
                },
            )
            .unwrap();
        let go_q = &go_files
            .iter()
            .find(|f| f.path == "users.queries.go")
            .unwrap()
            .content;
        assert!(go_q.contains("\"strings\""), "{go_q}");
        assert!(go_q.contains("\"fmt\""), "{go_q}");
        assert!(go_q.contains("id []int64, tags string"), "{go_q}");
        assert!(go_q.contains("name string, ids []int64"), "{go_q}");
        assert!(
            go_q.contains("q.db.Query(ctx, queryBuf.String(), queryArgs...)"),
            "{go_q}"
        );
    }
}
