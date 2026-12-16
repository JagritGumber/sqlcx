//! Compound query (`UNION`, `UNION ALL`, `INTERSECT`, `EXCEPT`) splitting,
//! column type/nullability unification, and per-branch scope extraction.

use crate::error::{Result, SqlcxError};
use crate::ir::{ColumnDef, EnumDef, TableDef};
use crate::parser::expr::{SqlDialect, unify_sql_types};
use crate::parser::joins::resolve_select_columns_for_dialect;
use crate::parser::{find_from_table_in_sql, mask_sql_literals_and_quoted_idents};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetOp {
    Union,
    UnionAll,
    Intersect,
    Except,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompoundBranch {
    /// Byte offset (inclusive) of this branch relative to the input SQL slice.
    pub start: usize,
    /// Byte offset (exclusive) of this branch relative to the input SQL slice.
    pub end: usize,
    /// Set operator immediately preceding this branch (`None` for the first branch).
    pub op_before: Option<SetOp>,
}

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

fn find_matching_paren(masked: &str, open_pos: usize) -> Option<usize> {
    let bytes = masked.as_bytes();
    if bytes.get(open_pos) != Some(&b'(') {
        return None;
    }
    let mut depth = 0i32;
    for (i, &b) in bytes.iter().enumerate().skip(open_pos) {
        match b {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

/// Trim leading/trailing whitespace and trailing `;`, and unwrap a single pair of
/// outer balanced parentheses around a branch while preserving exact byte offsets.
fn normalize_branch_span(masked: &str, mut start: usize, mut end: usize) -> (usize, usize) {
    let bytes = masked.as_bytes();
    loop {
        while start < end && bytes[start].is_ascii_whitespace() {
            start += 1;
        }
        while end > start && (bytes[end - 1].is_ascii_whitespace() || bytes[end - 1] == b';') {
            end -= 1;
        }
        if start < end
            && bytes[start] == b'('
            && bytes[end - 1] == b')'
            && find_matching_paren(masked, start) == Some(end - 1)
        {
            start += 1;
            end -= 1;
            continue;
        }
        break;
    }
    (start, end)
}

/// Split a SQL statement at top-level (depth 0, outside string literals)
/// `UNION [ALL|DISTINCT]`, `INTERSECT [ALL|DISTINCT]`, and `EXCEPT [ALL|DISTINCT]` operators.
pub fn split_compound_branches(sql: &str) -> Vec<CompoundBranch> {
    let masked = mask_sql_literals_and_quoted_idents(sql);
    let bytes = masked.as_bytes();
    let mut depth = 0i32;
    let mut branches = Vec::new();
    let mut cur_start = 0usize;
    let mut pending_op: Option<SetOp> = None;

    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'(' => {
                depth += 1;
                i += 1;
            }
            b')' => {
                depth = (depth - 1).max(0);
                i += 1;
            }
            _ if depth == 0 => {
                let matched = if keyword_at(bytes, i, b"UNION") {
                    Some((i + 5, SetOp::Union))
                } else if keyword_at(bytes, i, b"INTERSECT") {
                    Some((i + 9, SetOp::Intersect))
                } else if keyword_at(bytes, i, b"EXCEPT") {
                    Some((i + 6, SetOp::Except))
                } else {
                    None
                };

                if let Some((after_kw, base_op)) = matched {
                    let (b_start, b_end) = normalize_branch_span(&masked, cur_start, i);
                    if b_start < b_end {
                        branches.push(CompoundBranch {
                            start: b_start,
                            end: b_end,
                            op_before: pending_op,
                        });
                    }

                    let mut next = skip_ws(bytes, after_kw);
                    let final_op = if keyword_at(bytes, next, b"ALL") {
                        next += 3;
                        if base_op == SetOp::Union {
                            SetOp::UnionAll
                        } else {
                            base_op
                        }
                    } else if keyword_at(bytes, next, b"DISTINCT") {
                        next += 8;
                        base_op
                    } else {
                        base_op
                    };

                    cur_start = next;
                    pending_op = Some(final_op);
                    i = next;
                } else {
                    i += 1;
                }
            }
            _ => {
                i += 1;
            }
        }
    }

    let (b_start, b_end) = normalize_branch_span(&masked, cur_start, bytes.len());
    if b_start < b_end {
        branches.push(CompoundBranch {
            start: b_start,
            end: b_end,
            op_before: pending_op,
        });
    }

    branches
}

/// Returns true when the SQL statement has top-level `UNION`, `INTERSECT`, or `EXCEPT` branches.
pub fn is_compound_query(sql: &str) -> bool {
    split_compound_branches(sql).len() > 1
}

/// Resolve output columns for a SELECT or compound (`UNION` / `INTERSECT` / `EXCEPT`) query.
///
/// Output column names come from the first branch (per SQL standard). Nullability is unified
/// via logical OR across all branches, and compatible types are unified (with unknown/`NULL`
/// adopting known branch types and numeric widening). Mismatched branch column counts or
/// incompatible column types return clear parse errors.
pub fn resolve_compound_select_columns(
    sql: &str,
    table: Option<&TableDef>,
    schema_tables: &[TableDef],
    enums: &[EnumDef],
    dialect: SqlDialect,
    source_file: &str,
) -> Result<Vec<ColumnDef>> {
    let branches = split_compound_branches(sql);
    if branches.len() <= 1 {
        return resolve_select_columns_for_dialect(
            sql,
            table,
            schema_tables,
            enums,
            dialect,
            source_file,
        );
    }

    let mut branch_results: Vec<Vec<ColumnDef>> = Vec::with_capacity(branches.len());
    for branch in &branches {
        let branch_sql = &sql[branch.start..branch.end];
        let branch_table = find_from_table_in_sql(branch_sql, schema_tables);
        let cols = resolve_select_columns_for_dialect(
            branch_sql,
            branch_table,
            schema_tables,
            enums,
            dialect,
            source_file,
        )?;
        branch_results.push(cols);
    }

    let mut unified = branch_results[0].clone();
    for col in &mut unified {
        col.source_table = None;
    }

    let expected_len = unified.len();
    for (idx, branch_cols) in branch_results.iter().enumerate().skip(1) {
        let branch_num = idx + 1;
        if branch_cols.len() != expected_len {
            return Err(SqlcxError::ParseError {
                file: source_file.to_string(),
                message: format!(
                    "compound query branch {branch_num} selects {} column(s), expected {expected_len} to match branch 1",
                    branch_cols.len()
                ),
            });
        }

        for (col_idx, b_col) in branch_cols.iter().enumerate() {
            let u_col = &mut unified[col_idx];
            u_col.nullable = u_col.nullable || b_col.nullable;
            u_col.has_default = false;

            match unify_sql_types(&u_col.sql_type, &b_col.sql_type) {
                Some(merged_type) => {
                    u_col.sql_type = merged_type;
                }
                None => {
                    let display_name = u_col.alias.as_deref().unwrap_or(&u_col.name);
                    return Err(SqlcxError::ParseError {
                        file: source_file.to_string(),
                        message: format!(
                            "compound query branch {branch_num} column {} (`{display_name}`) has incompatible type `{}` (expected compatible with `{}`)",
                            col_idx + 1,
                            b_col.sql_type.raw,
                            u_col.sql_type.raw
                        ),
                    });
                }
            }
        }
    }

    Ok(unified)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::{SqlType, SqlTypeCategory};

    fn col(name: &str, raw: &str, category: SqlTypeCategory, nullable: bool) -> ColumnDef {
        ColumnDef {
            name: name.to_string(),
            alias: None,
            source_table: None,
            sql_type: SqlType {
                raw: raw.to_string(),
                normalized: raw.to_lowercase(),
                category,
                element_type: None,
                enum_name: None,
                enum_values: None,
                json_shape: None,
            },
            nullable,
            has_default: false,
        }
    }

    fn sample_tables() -> Vec<TableDef> {
        vec![
            TableDef {
                name: "users".to_string(),
                columns: vec![
                    col("id", "integer", SqlTypeCategory::Number, false),
                    col("name", "text", SqlTypeCategory::String, false),
                    col("bio", "text", SqlTypeCategory::String, true),
                    col("created_at", "timestamptz", SqlTypeCategory::Date, false),
                ],
                primary_key: vec!["id".to_string()],
                unique_constraints: vec![],
                kind: crate::ir::RelationKind::Table,
            },
            TableDef {
                name: "orgs".to_string(),
                columns: vec![
                    col("id", "bigint", SqlTypeCategory::Number, false),
                    col("slug", "text", SqlTypeCategory::String, false),
                    col("description", "text", SqlTypeCategory::String, true),
                ],
                primary_key: vec!["id".to_string()],
                unique_constraints: vec![],
                kind: crate::ir::RelationKind::Table,
            },
        ]
    }

    #[test]
    fn splits_union_union_all_intersect_and_except() {
        let sql = "SELECT id FROM users UNION ALL SELECT id FROM orgs EXCEPT SELECT id FROM users INTERSECT SELECT id FROM orgs;";
        let branches = split_compound_branches(sql);
        assert_eq!(branches.len(), 4);
        assert_eq!(branches[0].op_before, None);
        assert_eq!(branches[1].op_before, Some(SetOp::UnionAll));
        assert_eq!(branches[2].op_before, Some(SetOp::Except));
        assert_eq!(branches[3].op_before, Some(SetOp::Intersect));
        assert_eq!(
            &sql[branches[0].start..branches[0].end],
            "SELECT id FROM users"
        );
        assert_eq!(
            &sql[branches[1].start..branches[1].end],
            "SELECT id FROM orgs"
        );
    }

    #[test]
    fn ignores_union_inside_string_literals_and_subqueries() {
        let sql = "SELECT id, 'UNION ALL' AS tag FROM users WHERE id IN (SELECT id FROM users UNION SELECT id FROM orgs)";
        let branches = split_compound_branches(sql);
        assert_eq!(branches.len(), 1);
        assert!(!is_compound_query(sql));
    }

    #[test]
    fn unifies_nullability_and_widens_numeric_types() {
        let tables = sample_tables();
        let sql = "SELECT id, name AS label FROM users UNION ALL SELECT id, description FROM orgs ORDER BY id;";
        let cols = resolve_compound_select_columns(
            sql,
            Some(&tables[0]),
            &tables,
            &[],
            SqlDialect::Postgres,
            "q.sql",
        )
        .unwrap();
        assert_eq!(cols.len(), 2);
        // Column names come from branch 1
        assert_eq!(cols[0].name, "id");
        // integer + bigint -> bigint
        assert_eq!(cols[0].sql_type.normalized, "bigint");
        assert!(!cols[0].nullable);

        assert_eq!(cols[1].alias.as_deref(), Some("label"));
        assert_eq!(cols[1].sql_type.category, SqlTypeCategory::String);
        // NOT NULL + nullable -> nullable
        assert!(cols[1].nullable);
    }

    #[test]
    fn unifies_null_literal_with_typed_column() {
        let tables = sample_tables();
        let sql = "SELECT id, NULL AS detail FROM users UNION SELECT id, slug FROM orgs;";
        let cols = resolve_compound_select_columns(
            sql,
            Some(&tables[0]),
            &tables,
            &[],
            SqlDialect::Postgres,
            "q.sql",
        )
        .unwrap();
        assert_eq!(cols.len(), 2);
        assert_eq!(cols[1].alias.as_deref(), Some("detail"));
        assert_eq!(cols[1].sql_type.category, SqlTypeCategory::String);
        assert!(cols[1].nullable);
    }

    #[test]
    fn supports_parenthesized_branches() {
        let tables = sample_tables();
        let sql = "(SELECT id, name FROM users) INTERSECT (SELECT id, slug FROM orgs)";
        let cols = resolve_compound_select_columns(
            sql,
            Some(&tables[0]),
            &tables,
            &[],
            SqlDialect::Postgres,
            "q.sql",
        )
        .unwrap();
        assert_eq!(cols.len(), 2);
        assert_eq!(cols[0].sql_type.normalized, "bigint");
        assert_eq!(cols[1].sql_type.category, SqlTypeCategory::String);
        assert!(!cols[1].nullable);
    }

    #[test]
    fn rejects_mismatched_column_count() {
        let tables = sample_tables();
        let sql = "SELECT id, name FROM users UNION ALL SELECT id FROM orgs;";
        let err = resolve_compound_select_columns(
            sql,
            Some(&tables[0]),
            &tables,
            &[],
            SqlDialect::Postgres,
            "q.sql",
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("branch 2 selects 1 column(s), expected 2"),
            "{msg}"
        );
    }

    #[test]
    fn rejects_incompatible_column_types() {
        let tables = sample_tables();
        let sql = "SELECT id, created_at FROM users UNION SELECT id, slug FROM orgs;";
        let err = resolve_compound_select_columns(
            sql,
            Some(&tables[0]),
            &tables,
            &[],
            SqlDialect::Postgres,
            "q.sql",
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("incompatible type"), "{msg}");
    }
}
