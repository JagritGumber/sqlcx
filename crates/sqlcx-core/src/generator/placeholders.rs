//! Shared, comment- and quote-aware SQL placeholder rewriting for codegen drivers.
//!
//! Safely preserves placeholders that appear inside:
//! - Single-quoted SQL string literals (`'...'`, including `''` escaped quotes)
//! - Double-quoted SQL identifiers (`"..."`, including `""` escaped quotes)
//! - Single-line SQL comments (`-- ...`)
//! - Block SQL comments (`/* ... */`)

use crate::ir::ParamDef;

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
}
