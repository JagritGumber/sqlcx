//! Upsert clause parsing for PostgreSQL, SQLite, and MySQL.
//!
//! Supports:
//! - PostgreSQL / SQLite: `INSERT INTO ... ON CONFLICT (...) [WHERE ...] DO NOTHING [RETURNING ...]`
//! - PostgreSQL / SQLite: `INSERT INTO ... ON CONFLICT (...) [WHERE ...] DO UPDATE SET ... [WHERE ...] [RETURNING ...]`
//! - PostgreSQL: `INSERT INTO ... ON CONFLICT ON CONSTRAINT <name> DO UPDATE SET ... / DO NOTHING`
//! - MySQL: `INSERT INTO ... VALUES (...) [AS alias] ON DUPLICATE KEY UPDATE ...`

use std::sync::LazyLock;

use regex::Regex;

use crate::parser::{mask_sql_literals_and_quoted_idents, split_column_defs, strip_ident_quotes};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpsertKind {
    OnConflictDoNothing,
    OnConflictDoUpdate,
    OnDuplicateKeyUpdate,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpsertAssignment {
    pub column: String,
    pub expr: String,
    pub expr_start: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedUpsert {
    pub kind: UpsertKind,
    /// Optional alias on `INSERT INTO tbl AS alias (...)` or MySQL `VALUES (...) AS alias`
    pub target_alias: Option<String>,
    /// Simple column names in `ON CONFLICT (col1, col2)` (expressions skipped)
    pub conflict_columns: Vec<String>,
    /// Optional `WHERE ...` predicate on the conflict target (`start_offset`, `clause_text`)
    pub conflict_where: Option<(usize, String)>,
    /// Assignments from `DO UPDATE SET ...` or `ON DUPLICATE KEY UPDATE ...`
    pub assignments: Vec<UpsertAssignment>,
    /// Optional `WHERE ...` predicate after `DO UPDATE SET ...` (`start_offset`, `clause_text`)
    pub update_where: Option<(usize, String)>,
}

static INSERT_TABLE_ALIAS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?is)^\s*INSERT\s+(?:(?:OR\s+(?:REPLACE|IGNORE|ABORT|FAIL|ROLLBACK)|IGNORE)\s+)?INTO\s+(?:[`"\[]?\w+[`"\]]?\.)?[`"\[]?\w+[`"\]]?\s+AS\s+([`"\[]?\w+[`"\]]?)"#,
    )
    .unwrap()
});

static MYSQL_VALUES_ALIAS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?is)\)\s+AS\s+([`"\[]?\w+[`"\]]?)\s+ON\s+DUPLICATE\s+KEY\s+UPDATE\b"#).unwrap()
});

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn keyword_at(bytes: &[u8], pos: usize, kw: &[u8]) -> bool {
    if pos + kw.len() > bytes.len() {
        return false;
    }
    if pos > 0 && is_ident_byte(bytes[pos - 1]) {
        return false;
    }
    if pos + kw.len() < bytes.len() && is_ident_byte(bytes[pos + kw.len()]) {
        return false;
    }
    bytes[pos..pos + kw.len()].eq_ignore_ascii_case(kw)
}

fn skip_ws(bytes: &[u8], mut pos: usize) -> usize {
    while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
        pos += 1;
    }
    pos
}

/// Match a sequence of whitespace-separated keywords starting at `pos`.
/// Returns the byte position immediately after the last keyword.
fn match_kw_seq(bytes: &[u8], mut pos: usize, kws: &[&[u8]]) -> Option<usize> {
    for (idx, kw) in kws.iter().enumerate() {
        if idx > 0 {
            let next = skip_ws(bytes, pos);
            if next == pos {
                return None;
            }
            pos = next;
        }
        if !keyword_at(bytes, pos, kw) {
            return None;
        }
        pos += kw.len();
    }
    Some(pos)
}

/// Find the first depth-0 occurrence of a keyword sequence starting at or after `from`.
/// Returns `(start_of_first_kw, end_of_last_kw)`.
fn find_kw_seq_depth0(scan: &str, from: usize, kws: &[&[u8]]) -> Option<(usize, usize)> {
    let bytes = scan.as_bytes();
    let mut depth = 0i32;
    let mut i = from;
    while i < bytes.len() {
        match bytes[i] {
            b'(' => depth += 1,
            b')' => depth = (depth - 1).max(0),
            _ if depth == 0 => {
                if let Some(end) = match_kw_seq(bytes, i, kws) {
                    return Some((i, end));
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn find_matching_paren(bytes: &[u8], open_pos: usize) -> Option<usize> {
    if bytes.get(open_pos) != Some(&b'(') {
        return None;
    }
    let mut depth = 0i32;
    for (idx, &b) in bytes.iter().enumerate().skip(open_pos) {
        match b {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(idx);
                }
            }
            _ => {}
        }
    }
    None
}

/// Extract simple column identifiers from a parenthesized `ON CONFLICT (...)` target list.
/// Complex index expressions (e.g. `lower(email)`) are skipped so they do not trigger
/// false unknown-column diagnostics.
fn parse_conflict_target_columns(inner: &str) -> Vec<String> {
    let mut cols = Vec::new();
    for item in split_column_defs(inner) {
        let trimmed = item.trim();
        if trimmed.is_empty() || trimmed.contains('(') {
            continue;
        }
        // Take the first token (handles `email ASC NULLS LAST` or `"email" COLLATE "C"`).
        let first_tok =
            if trimmed.starts_with('"') || trimmed.starts_with('`') || trimmed.starts_with('[') {
                let close = match trimmed.as_bytes()[0] {
                    b'[' => ']',
                    q => q as char,
                };
                if let Some(end) = trimmed[1..].find(close) {
                    &trimmed[..end + 2]
                } else {
                    continue;
                }
            } else {
                trimmed.split_whitespace().next().unwrap_or("")
            };

        let col = strip_ident_quotes(first_tok).to_lowercase();
        if !col.is_empty() && col.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            cols.push(col);
        }
    }
    cols
}

/// Parse comma-separated `col = expr` assignments from a SET / UPDATE body,
/// preserving exact byte offsets relative to the full `masked_sql`.
fn parse_assignments(
    masked_sql: &str,
    body_start: usize,
    body_end: usize,
) -> Vec<UpsertAssignment> {
    let body = &masked_sql[body_start..body_end];
    let bytes = body.as_bytes();
    let mut assignments = Vec::new();
    let mut seg_start = 0usize;
    let mut depth = 0i32;

    let mut push_segment = |start: usize, end: usize| {
        let slice = &body[start..end];
        let trimmed = slice.trim();
        if trimmed.is_empty() {
            return;
        }
        let lead_ws = slice.len() - slice.trim_start().len();
        let abs_seg_start = body_start + start + lead_ws;

        // Find the top-level `=` separating LHS column from RHS expression.
        let mut d = 0i32;
        let mut eq_pos = None;
        for (idx, b) in trimmed.as_bytes().iter().enumerate() {
            match b {
                b'(' => d += 1,
                b')' => d = (d - 1).max(0),
                b'=' if d == 0 => {
                    eq_pos = Some(idx);
                    break;
                }
                _ => {}
            }
        }

        let Some(eq_idx) = eq_pos else {
            return;
        };

        let lhs = trimmed[..eq_idx].trim();
        let rhs_raw = &trimmed[eq_idx + 1..];
        let rhs_trimmed = rhs_raw.trim();
        if lhs.is_empty() || rhs_trimmed.is_empty() {
            return;
        }

        // Skip multi-column tuple assignments `(a, b) = (c, d)` for LHS col validation,
        // otherwise extract simple or table-qualified column name (`col` or `tbl.col`).
        if lhs.starts_with('(') {
            return;
        }
        let col_part = lhs.rsplit('.').next().unwrap_or(lhs).trim();
        let column = strip_ident_quotes(col_part).to_lowercase();
        if column.is_empty() {
            return;
        }

        let rhs_lead_ws = rhs_raw.len() - rhs_raw.trim_start().len();
        let expr_start = abs_seg_start + eq_idx + 1 + rhs_lead_ws;

        assignments.push(UpsertAssignment {
            column,
            expr: rhs_trimmed.to_string(),
            expr_start,
        });
    };

    for (idx, &b) in bytes.iter().enumerate() {
        match b {
            b'(' => depth += 1,
            b')' => depth = (depth - 1).max(0),
            b',' if depth == 0 => {
                push_segment(seg_start, idx);
                seg_start = idx + 1;
            }
            _ => {}
        }
    }
    push_segment(seg_start, bytes.len());

    assignments
}

/// Find the end of the current top-level clause before `RETURNING` or `;`.
fn find_clause_end(scan: &str, start: usize, stop_kws: &[&[u8]]) -> usize {
    let bytes = scan.as_bytes();
    let mut depth = 0i32;
    let mut i = start;
    while i < bytes.len() {
        match bytes[i] {
            b'(' => depth += 1,
            b')' => depth = (depth - 1).max(0),
            b';' if depth == 0 => return i,
            _ if depth == 0 && stop_kws.iter().any(|kw| keyword_at(bytes, i, kw)) => return i,
            _ => {}
        }
        i += 1;
    }
    bytes.len()
}

/// Extract optional alias declared on `INSERT INTO tbl AS alias (...)` or MySQL `VALUES (...) AS alias`.
pub(crate) fn extract_insert_target_alias(masked_sql: &str) -> Option<String> {
    if let Some(cap) = INSERT_TABLE_ALIAS_RE.captures(masked_sql) {
        return Some(strip_ident_quotes(&cap[1]).to_lowercase());
    }
    if let Some(cap) = MYSQL_VALUES_ALIAS_RE.captures(masked_sql) {
        return Some(strip_ident_quotes(&cap[1]).to_lowercase());
    }
    None
}

/// Parse an upsert clause (`ON CONFLICT ...` or `ON DUPLICATE KEY UPDATE ...`) from
/// a string-literal-masked SQL statement.
pub(crate) fn parse_upsert(masked_sql: &str) -> Option<ParsedUpsert> {
    let scan = mask_sql_literals_and_quoted_idents(masked_sql);
    let scan_bytes = scan.as_bytes();
    let target_alias = extract_insert_target_alias(masked_sql);

    // 1. PostgreSQL / SQLite: `ON CONFLICT ... DO NOTHING | DO UPDATE SET ...`
    if let Some((_, after_on_conflict)) = find_kw_seq_depth0(&scan, 0, &[b"ON", b"CONFLICT"]) {
        let mut pos = skip_ws(scan_bytes, after_on_conflict);
        let mut conflict_columns = Vec::new();
        let mut conflict_where = None;

        // Optional conflict target: `ON CONSTRAINT <name>` or `(col1, col2)`
        if let Some(after_on_constraint) = match_kw_seq(scan_bytes, pos, &[b"ON", b"CONSTRAINT"]) {
            pos = skip_ws(scan_bytes, after_on_constraint);
            // Skip constraint name token (quoted or bare)
            if pos < scan_bytes.len() {
                if matches!(scan_bytes[pos], b'"' | b'`' | b'[') {
                    let close = if scan_bytes[pos] == b'[' {
                        b']'
                    } else {
                        scan_bytes[pos]
                    };
                    pos += 1;
                    while pos < scan_bytes.len() && scan_bytes[pos] != close {
                        pos += 1;
                    }
                    if pos < scan_bytes.len() {
                        pos += 1;
                    }
                } else {
                    while pos < scan_bytes.len() && is_ident_byte(scan_bytes[pos]) {
                        pos += 1;
                    }
                }
            }
            pos = skip_ws(scan_bytes, pos);
        } else if scan_bytes.get(pos) == Some(&b'(')
            && let Some(close_pos) = find_matching_paren(scan_bytes, pos)
        {
            let inner = &masked_sql[pos + 1..close_pos];
            conflict_columns = parse_conflict_target_columns(inner);
            pos = skip_ws(scan_bytes, close_pos + 1);
        }

        // Optional index predicate `WHERE <pred>` before `DO`
        if keyword_at(scan_bytes, pos, b"WHERE") {
            let pred_start = skip_ws(scan_bytes, pos + b"WHERE".len());
            let (do_start, _) = find_kw_seq_depth0(&scan, pred_start, &[b"DO"])?;
            let raw_pred = &masked_sql[pred_start..do_start];
            let trimmed_pred = raw_pred.trim();
            if !trimmed_pred.is_empty() {
                let lead = raw_pred.len() - raw_pred.trim_start().len();
                conflict_where = Some((pred_start + lead, trimmed_pred.to_string()));
            }
            pos = do_start;
        } else {
            let (do_start, _) = find_kw_seq_depth0(&scan, pos, &[b"DO"])?;
            pos = do_start;
        }

        if match_kw_seq(scan_bytes, pos, &[b"DO", b"NOTHING"]).is_some() {
            return Some(ParsedUpsert {
                kind: UpsertKind::OnConflictDoNothing,
                target_alias,
                conflict_columns,
                conflict_where,
                assignments: Vec::new(),
                update_where: None,
            });
        }

        if let Some(after_set) = match_kw_seq(scan_bytes, pos, &[b"DO", b"UPDATE", b"SET"]) {
            let set_start = skip_ws(scan_bytes, after_set);
            let set_end = find_clause_end(&scan, set_start, &[b"WHERE", b"RETURNING"]);
            let assignments = parse_assignments(masked_sql, set_start, set_end);

            let mut update_where = None;
            let after_set_end = skip_ws(scan_bytes, set_end);
            if keyword_at(scan_bytes, after_set_end, b"WHERE") {
                let where_start = skip_ws(scan_bytes, after_set_end + b"WHERE".len());
                let where_end = find_clause_end(&scan, where_start, &[b"RETURNING"]);
                let raw_where = &masked_sql[where_start..where_end];
                let trimmed_where = raw_where.trim();
                if !trimmed_where.is_empty() {
                    let lead = raw_where.len() - raw_where.trim_start().len();
                    update_where = Some((where_start + lead, trimmed_where.to_string()));
                }
            }

            return Some(ParsedUpsert {
                kind: UpsertKind::OnConflictDoUpdate,
                target_alias,
                conflict_columns,
                conflict_where,
                assignments,
                update_where,
            });
        }

        return None;
    }

    // 2. MySQL: `ON DUPLICATE KEY UPDATE col = expr, ...`
    if let Some((_, after_odku)) =
        find_kw_seq_depth0(&scan, 0, &[b"ON", b"DUPLICATE", b"KEY", b"UPDATE"])
    {
        let set_start = skip_ws(scan_bytes, after_odku);
        let set_end = find_clause_end(&scan, set_start, &[b"RETURNING"]);
        let assignments = parse_assignments(masked_sql, set_start, set_end);

        return Some(ParsedUpsert {
            kind: UpsertKind::OnDuplicateKeyUpdate,
            target_alias,
            conflict_columns: Vec::new(),
            conflict_where: None,
            assignments,
            update_where: None,
        });
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::mask_sql_string_literals;

    #[test]
    fn parses_pg_on_conflict_do_update_with_where_and_returning() {
        let sql = r#"
INSERT INTO users AS u (email, name, bio)
VALUES ($1, $2, $3)
ON CONFLICT (email) WHERE bio IS NOT NULL
DO UPDATE SET
  name = EXCLUDED.name,
  bio = COALESCE($4, u.bio)
WHERE u.status = $5
RETURNING id, email, name;
"#;
        let masked = mask_sql_string_literals(sql);
        let parsed = parse_upsert(&masked).expect("should parse upsert");
        assert_eq!(parsed.kind, UpsertKind::OnConflictDoUpdate);
        assert_eq!(parsed.target_alias.as_deref(), Some("u"));
        assert_eq!(parsed.conflict_columns, vec!["email"]);
        assert_eq!(
            parsed.conflict_where.as_ref().map(|(_, s)| s.as_str()),
            Some("bio IS NOT NULL")
        );
        assert_eq!(parsed.assignments.len(), 2);
        assert_eq!(parsed.assignments[0].column, "name");
        assert_eq!(parsed.assignments[0].expr, "EXCLUDED.name");
        assert_eq!(parsed.assignments[1].column, "bio");
        assert_eq!(parsed.assignments[1].expr, "COALESCE($4, u.bio)");
        assert_eq!(
            parsed.update_where.as_ref().map(|(_, s)| s.as_str()),
            Some("u.status = $5")
        );
    }

    #[test]
    fn parses_on_conflict_do_nothing_and_on_constraint() {
        let sql1 = "INSERT INTO users (email, name) VALUES ($1, $2) ON CONFLICT (email) DO NOTHING RETURNING *;";
        let p1 = parse_upsert(&mask_sql_string_literals(sql1)).unwrap();
        assert_eq!(p1.kind, UpsertKind::OnConflictDoNothing);
        assert_eq!(p1.conflict_columns, vec!["email"]);
        assert!(p1.assignments.is_empty());

        let sql2 = "INSERT INTO users (email, name) VALUES ($1, $2) ON CONFLICT ON CONSTRAINT uq_users_email DO UPDATE SET name = $3;";
        let p2 = parse_upsert(&mask_sql_string_literals(sql2)).unwrap();
        assert_eq!(p2.kind, UpsertKind::OnConflictDoUpdate);
        assert!(p2.conflict_columns.is_empty());
        assert_eq!(p2.assignments.len(), 1);
        assert_eq!(p2.assignments[0].column, "name");
        assert_eq!(p2.assignments[0].expr, "$3");
    }

    #[test]
    fn parses_mysql_on_duplicate_key_update_with_alias() {
        let sql = "INSERT INTO users (email, name, bio) VALUES (?, ?, ?) AS new_u ON DUPLICATE KEY UPDATE name = new_u.name, bio = COALESCE(?, bio);";
        let p = parse_upsert(&mask_sql_string_literals(sql)).unwrap();
        assert_eq!(p.kind, UpsertKind::OnDuplicateKeyUpdate);
        assert_eq!(p.target_alias.as_deref(), Some("new_u"));
        assert_eq!(p.assignments.len(), 2);
        assert_eq!(p.assignments[0].column, "name");
        assert_eq!(p.assignments[1].column, "bio");
        assert_eq!(p.assignments[1].expr, "COALESCE(?, bio)");
    }

    #[test]
    fn returns_none_for_plain_insert() {
        let sql = "INSERT INTO users (email, name) VALUES ($1, $2) RETURNING id;";
        assert!(parse_upsert(&mask_sql_string_literals(sql)).is_none());
    }
}
