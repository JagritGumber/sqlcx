//! Named parameter parsing and dialect placeholder rewriting for
//! `sqlc.arg('name')`, `sqlc.narg('name')`, and `@name`.
//!
//! Safely skips single-quoted strings, double-quoted identifiers,
//! backtick-quoted identifiers, line comments (`--`), and block comments
//! (`/* ... */`), as well as Postgres operators (`@>`, `<@`, `@@`) and
//! MySQL system variables (`@@version`).

use std::collections::HashMap;

use crate::generator::placeholders::match_sqlc_slice_at;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NamedParamDialect {
    /// Postgres numbered placeholders (`$1`, `$2`, ...).
    Dollar,
    /// MySQL and SQLite positional `?` placeholders with occurrence mapping.
    QuestionMark,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NamedSyntaxKind {
    Arg,
    Narg,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamedParamMeta {
    pub name: String,
    pub nullable: bool,
}

#[derive(Debug, Clone)]
pub struct RewrittenNamedSql {
    pub sql: String,
    pub named_meta: HashMap<u32, NamedParamMeta>,
    /// For `QuestionMark` dialect: map from byte offset of each `?` in `sql` to its 1-based param index.
    pub qmark_index_by_pos: HashMap<usize, u32>,
    /// For `QuestionMark` dialect: slice occurrences `(start, end, idx, name)` in `sql`.
    pub indexed_slices: Vec<(usize, usize, u32, String)>,
    /// Sorted unique 1-based param indices (populated for `QuestionMark` dialect).
    pub all_indices: Vec<u32>,
    /// For `QuestionMark` dialect: 1-based param index of each `?` in SQL document order,
    /// populated only when `?` occurrences do not match sequential `1..=k` (e.g. deduplicated named params).
    pub param_occurrences: Vec<u32>,
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

/// Match `sqlc.arg(...)` or `sqlc.narg(...)` at byte offset `pos`.
fn match_sqlc_arg_at(sql: &str, pos: usize) -> Option<(usize, NamedSyntaxKind, String)> {
    let bytes = sql.as_bytes();
    if pos > 0 && is_ident_byte(bytes[pos - 1]) {
        return None;
    }

    let (kind, head_len) =
        if pos + 9 <= bytes.len() && bytes[pos..pos + 9].eq_ignore_ascii_case(b"sqlc.narg") {
            (NamedSyntaxKind::Narg, 9)
        } else if pos + 8 <= bytes.len() && bytes[pos..pos + 8].eq_ignore_ascii_case(b"sqlc.arg") {
            (NamedSyntaxKind::Arg, 8)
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
        let start = i;
        while i < bytes.len() && bytes[i] != quote {
            i += 1;
        }
        if i >= bytes.len() || i == start {
            return None;
        }
        let s = sql[start..i].trim().to_string();
        i += 1;
        s
    } else {
        let start = i;
        while i < bytes.len() && is_ident_byte(bytes[i]) {
            i += 1;
        }
        if i == start {
            return None;
        }
        sql[start..i].to_string()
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
    Some((i + 1, kind, name))
}

/// Match `@name` at byte offset `pos`.
/// Rejects `@@var`, `ident@name`, and operators like `@>`.
fn match_at_param_at(sql: &str, pos: usize) -> Option<(usize, String)> {
    let bytes = sql.as_bytes();
    if bytes.get(pos) != Some(&b'@') {
        return None;
    }
    if pos > 0 && (is_ident_byte(bytes[pos - 1]) || bytes[pos - 1] == b'@') {
        return None;
    }
    let start = pos + 1;
    if start >= bytes.len() || !is_ident_start(bytes[start]) {
        return None;
    }
    let mut end = start + 1;
    while end < bytes.len() && is_ident_byte(bytes[end]) {
        end += 1;
    }
    Some((end, sql[start..end].to_string()))
}

/// Find the maximum existing `$N` placeholder index in `sql` outside strings,
/// quoted identifiers, and comments.
fn max_existing_dollar_index(sql: &str) -> u32 {
    let bytes = sql.as_bytes();
    let mut max_idx = 0u32;
    let mut i = 0usize;
    let mut in_single_quote = false;
    let mut in_double_quote = false;
    let mut in_backtick = false;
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
        if in_backtick {
            if b == b'`' {
                if bytes.get(i + 1) == Some(&b'`') {
                    i += 2;
                    continue;
                }
                in_backtick = false;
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
        if b == b'`' {
            in_backtick = true;
            i += 1;
            continue;
        }

        if b == b'$' && bytes.get(i + 1).is_some_and(|d| d.is_ascii_digit()) {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if let Ok(n) = sql[i + 1..j].parse::<u32>() {
                max_idx = max_idx.max(n);
            }
            i = j;
            continue;
        }

        i += 1;
    }

    max_idx
}

/// Rewrite `sqlc.arg(...)`, `sqlc.narg(...)`, and `@name` into dialect placeholders,
/// deduplicating repeated named parameters by case-insensitive name and resolving
/// nullable (`sqlc.narg`) vs required (`sqlc.arg` / `@name`) overrides.
pub fn rewrite_named_params(sql: &str, dialect: NamedParamDialect) -> RewrittenNamedSql {
    let bytes = sql.as_bytes();
    let mut out = String::with_capacity(sql.len());
    let mut named_index_by_key: HashMap<String, u32> = HashMap::new();
    let mut named_meta: HashMap<u32, NamedParamMeta> = HashMap::new();
    let mut slice_index_by_key: HashMap<String, u32> = HashMap::new();
    let mut qmark_index_by_pos: HashMap<usize, u32> = HashMap::new();
    let mut indexed_slices: Vec<(usize, usize, u32, String)> = Vec::new();
    let mut qmark_occurrences: Vec<u32> = Vec::new();
    let mut all_indices: Vec<u32> = Vec::new();
    let mut has_named_param = false;
    let mut has_reused_named_param = false;

    let mut next_idx = match dialect {
        NamedParamDialect::Dollar => max_existing_dollar_index(sql),
        NamedParamDialect::QuestionMark => 0,
    };

    let mut i = 0usize;
    let mut in_single_quote = false;
    let mut in_double_quote = false;
    let mut in_backtick = false;
    let mut in_line_comment = false;
    let mut in_block_comment = false;

    while i < bytes.len() {
        let ch = sql[i..].chars().next().unwrap();
        let ch_len = ch.len_utf8();

        if in_line_comment {
            out.push(ch);
            if ch == '\n' {
                in_line_comment = false;
            }
            i += ch_len;
            continue;
        }
        if in_block_comment {
            if ch == '*' && bytes.get(i + 1) == Some(&b'/') {
                out.push_str("*/");
                in_block_comment = false;
                i += 2;
                continue;
            }
            out.push(ch);
            i += ch_len;
            continue;
        }
        if in_single_quote {
            if ch == '\'' {
                if bytes.get(i + 1) == Some(&b'\'') {
                    out.push_str("''");
                    i += 2;
                    continue;
                }
                in_single_quote = false;
            }
            out.push(ch);
            i += ch_len;
            continue;
        }
        if in_double_quote {
            if ch == '"' {
                if bytes.get(i + 1) == Some(&b'"') {
                    out.push_str("\"\"");
                    i += 2;
                    continue;
                }
                in_double_quote = false;
            }
            out.push(ch);
            i += ch_len;
            continue;
        }
        if in_backtick {
            if ch == '`' {
                if bytes.get(i + 1) == Some(&b'`') {
                    out.push_str("``");
                    i += 2;
                    continue;
                }
                in_backtick = false;
            }
            out.push(ch);
            i += ch_len;
            continue;
        }

        if ch == '-' && bytes.get(i + 1) == Some(&b'-') {
            out.push_str("--");
            in_line_comment = true;
            i += 2;
            continue;
        }
        if ch == '/' && bytes.get(i + 1) == Some(&b'*') {
            out.push_str("/*");
            in_block_comment = true;
            i += 2;
            continue;
        }
        if ch == '\'' {
            out.push(ch);
            in_single_quote = true;
            i += ch_len;
            continue;
        }
        if ch == '"' {
            out.push(ch);
            in_double_quote = true;
            i += ch_len;
            continue;
        }
        if ch == '`' {
            out.push(ch);
            in_backtick = true;
            i += ch_len;
            continue;
        }

        // Preserve sqlc.slice(...) verbatim while tracking its index for QuestionMark dialects
        if let Some((end, slice_name)) = match_sqlc_slice_at(sql, i) {
            let out_start = out.len();
            out.push_str(&sql[i..end]);
            let out_end = out.len();
            if dialect == NamedParamDialect::QuestionMark {
                let key = slice_name.to_lowercase();
                let idx = *slice_index_by_key.entry(key).or_insert_with(|| {
                    next_idx += 1;
                    all_indices.push(next_idx);
                    next_idx
                });
                indexed_slices.push((out_start, out_end, idx, slice_name));
            }
            i = end;
            continue;
        }

        // Match sqlc.arg(...) / sqlc.narg(...)
        if let Some((end, kind, name)) = match_sqlc_arg_at(sql, i) {
            has_named_param = true;
            let key = name.to_lowercase();
            let idx = if let Some(&existing) = named_index_by_key.get(&key) {
                has_reused_named_param = true;
                if kind == NamedSyntaxKind::Narg
                    && let Some(meta) = named_meta.get_mut(&existing)
                {
                    meta.nullable = true;
                }
                existing
            } else {
                next_idx += 1;
                let assigned = next_idx;
                named_index_by_key.insert(key, assigned);
                named_meta.insert(
                    assigned,
                    NamedParamMeta {
                        name,
                        nullable: kind == NamedSyntaxKind::Narg,
                    },
                );
                if dialect == NamedParamDialect::QuestionMark {
                    all_indices.push(assigned);
                }
                assigned
            };

            match dialect {
                NamedParamDialect::Dollar => out.push_str(&format!("${idx}")),
                NamedParamDialect::QuestionMark => {
                    let pos = out.len();
                    out.push('?');
                    qmark_index_by_pos.insert(pos, idx);
                    qmark_occurrences.push(idx);
                }
            }
            i = end;
            continue;
        }

        // Match @name
        if let Some((end, name)) = match_at_param_at(sql, i) {
            has_named_param = true;
            let key = name.to_lowercase();
            let idx = if let Some(&existing) = named_index_by_key.get(&key) {
                has_reused_named_param = true;
                existing
            } else {
                next_idx += 1;
                let assigned = next_idx;
                named_index_by_key.insert(key, assigned);
                named_meta.insert(
                    assigned,
                    NamedParamMeta {
                        name,
                        nullable: false,
                    },
                );
                if dialect == NamedParamDialect::QuestionMark {
                    all_indices.push(assigned);
                }
                assigned
            };

            match dialect {
                NamedParamDialect::Dollar => out.push_str(&format!("${idx}")),
                NamedParamDialect::QuestionMark => {
                    let pos = out.len();
                    out.push('?');
                    qmark_index_by_pos.insert(pos, idx);
                    qmark_occurrences.push(idx);
                }
            }
            i = end;
            continue;
        }

        // Positional `?` in QuestionMark dialects
        if ch == '?' && dialect == NamedParamDialect::QuestionMark {
            next_idx += 1;
            let assigned = next_idx;
            let pos = out.len();
            out.push('?');
            all_indices.push(assigned);
            qmark_index_by_pos.insert(pos, assigned);
            qmark_occurrences.push(assigned);
            i += 1;
            continue;
        }

        out.push(ch);
        i += ch_len;
    }

    let param_occurrences = if dialect == NamedParamDialect::QuestionMark
        && has_named_param
        && (has_reused_named_param
            || qmark_occurrences
                .iter()
                .enumerate()
                .any(|(pos, idx)| *idx != (pos as u32) + 1))
    {
        qmark_occurrences
    } else {
        Vec::new()
    };

    RewrittenNamedSql {
        sql: out,
        named_meta,
        qmark_index_by_pos,
        indexed_slices,
        all_indices,
        param_occurrences,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrites_and_deduplicates_named_params_in_postgres() {
        let sql = "SELECT * FROM users WHERE (sqlc.narg('email') IS NULL OR email = sqlc.narg('email')) AND status = @status AND id = sqlc.arg(user_id)";
        let res = rewrite_named_params(sql, NamedParamDialect::Dollar);
        assert_eq!(
            res.sql,
            "SELECT * FROM users WHERE ($1 IS NULL OR email = $1) AND status = $2 AND id = $3"
        );
        assert_eq!(res.named_meta[&1].name, "email");
        assert!(res.named_meta[&1].nullable);
        assert_eq!(res.named_meta[&2].name, "status");
        assert!(!res.named_meta[&2].nullable);
        assert_eq!(res.named_meta[&3].name, "user_id");
        assert!(!res.named_meta[&3].nullable);
        assert!(res.param_occurrences.is_empty());
    }

    #[test]
    fn rewrites_and_deduplicates_named_params_in_qmark_dialects() {
        let sql = "SELECT * FROM users WHERE (sqlc.narg('email') IS NULL OR email = @email) AND role = sqlc.arg(\"role\")";
        let res = rewrite_named_params(sql, NamedParamDialect::QuestionMark);
        assert_eq!(
            res.sql,
            "SELECT * FROM users WHERE (? IS NULL OR email = ?) AND role = ?"
        );
        assert_eq!(res.all_indices, vec![1, 2]);
        assert_eq!(res.param_occurrences, vec![1, 1, 2]);
        assert_eq!(res.named_meta[&1].name, "email");
        assert!(res.named_meta[&1].nullable);
        assert_eq!(res.named_meta[&2].name, "role");
        assert!(!res.named_meta[&2].nullable);
    }

    #[test]
    fn skips_strings_identifiers_comments_and_sql_operators() {
        let sql = "SELECT 'user@example.com', \"@quoted\", @@version, tags @> ARRAY['a'] FROM users WHERE email = @email -- @comment\n/* sqlc.arg('ignored') */";
        let res = rewrite_named_params(sql, NamedParamDialect::Dollar);
        assert_eq!(
            res.sql,
            "SELECT 'user@example.com', \"@quoted\", @@version, tags @> ARRAY['a'] FROM users WHERE email = $1 -- @comment\n/* sqlc.arg('ignored') */"
        );
        assert_eq!(res.named_meta.len(), 1);
        assert_eq!(res.named_meta[&1].name, "email");
    }

    #[test]
    fn mixes_existing_dollar_params_with_named_params_without_collision() {
        let sql = "SELECT * FROM users WHERE id = $1 AND (sqlc.narg('email') IS NULL OR email = sqlc.narg('email'))";
        let res = rewrite_named_params(sql, NamedParamDialect::Dollar);
        assert_eq!(
            res.sql,
            "SELECT * FROM users WHERE id = $1 AND ($2 IS NULL OR email = $2)"
        );
        assert_eq!(res.named_meta[&2].name, "email");
        assert!(res.named_meta[&2].nullable);
    }

    #[test]
    fn emits_nullable_and_deduplicated_named_params_across_all_languages() {
        use crate::config::TargetConfig;
        use crate::generator::resolve_language;
        use crate::ir::SqlcxIR;
        use crate::parser::DatabaseParser;
        use crate::parser::mysql::MySqlParser;

        let schema = r#"
CREATE TABLE users (
  id INT AUTO_INCREMENT PRIMARY KEY,
  email VARCHAR(255) NOT NULL,
  is_active TINYINT(1) NOT NULL
);
"#;
        let queries_sql = r#"
-- name: SearchUsers :many
SELECT id, email FROM users
WHERE (sqlc.narg('email') IS NULL OR email = sqlc.narg('email'))
  AND is_active = @active;
"#;
        let parser = MySqlParser::new();
        let (tables, enums) = parser.parse_schema(schema).unwrap();
        let queries = parser
            .parse_queries(queries_sql, &tables, &enums, "queries/users.sql")
            .unwrap();
        let ir = SqlcxIR {
            tables,
            queries,
            enums,
        };

        // TypeScript (mysql2)
        let ts_files = resolve_language("typescript", "typebox", "mysql2")
            .unwrap()
            .generate(
                &ir,
                &TargetConfig {
                    language: "typescript".to_string(),
                    out: "./out".to_string(),
                    schema: "typebox".to_string(),
                    driver: "mysql2".to_string(),
                    overrides: HashMap::new(),
                },
            )
            .unwrap();
        let ts_q = &ts_files
            .iter()
            .find(|f| f.path == "users.queries.ts")
            .unwrap()
            .content;
        assert!(ts_q.contains("email: string | null;"), "{ts_q}");
        assert!(ts_q.contains("active: boolean;"), "{ts_q}");
        assert!(
            ts_q.contains("[params.email, params.email, params.active]"),
            "{ts_q}"
        );

        // Rust (sqlx-mysql)
        let rs_files = resolve_language("rust", "serde", "sqlx-mysql")
            .unwrap()
            .generate(
                &ir,
                &TargetConfig {
                    language: "rust".to_string(),
                    out: "./out".to_string(),
                    schema: "serde".to_string(),
                    driver: "sqlx-mysql".to_string(),
                    overrides: HashMap::new(),
                },
            )
            .unwrap();
        let rs_q = &rs_files
            .iter()
            .find(|f| f.path == "users_queries.rs")
            .unwrap()
            .content;
        assert!(rs_q.contains("email: Option<&str>, active: bool"), "{rs_q}");
        assert_eq!(rs_q.matches(".bind(email.clone())").count(), 2, "{rs_q}");
        assert!(rs_q.contains(".bind(active)"), "{rs_q}");

        // Python (mysql-connector)
        let py_files = resolve_language("python", "pydantic", "mysql-connector")
            .unwrap()
            .generate(
                &ir,
                &TargetConfig {
                    language: "python".to_string(),
                    out: "./out".to_string(),
                    schema: "pydantic".to_string(),
                    driver: "mysql-connector".to_string(),
                    overrides: HashMap::new(),
                },
            )
            .unwrap();
        let py_q = &py_files
            .iter()
            .find(|f| f.path == "users_queries.py")
            .unwrap()
            .content;
        assert!(py_q.contains("email: str | None"), "{py_q}");
        assert!(py_q.contains("active: bool"), "{py_q}");
        assert!(
            py_q.contains("(params.email, params.email, params.active)"),
            "{py_q}"
        );

        // Go (database-sql-mysql)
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
            .find(|f| f.path == "users.queries.go")
            .unwrap()
            .content;
        assert!(go_q.contains("email *string, active bool"), "{go_q}");
        assert!(go_q.contains(", email, email, active)"), "{go_q}");
    }
}
