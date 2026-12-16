//! CTE (`WITH [RECURSIVE] ...`) parsing and virtual table resolution.
//!
//! Parses leading `WITH` clauses using a balanced-parenthesis scanner on
//! string-masked SQL, resolves each CTE's output columns into a virtual
//! [`TableDef`] (supporting column aliases, explicit CTE column lists,
//! chained CTEs, `WITH RECURSIVE` / `UNION [ALL]` anchor branches, and
//! `RETURNING` data-modifying CTEs), and returns the remaining main statement
//! along with per-CTE spans for scoped parameter inference.

use crate::error::{Result, SqlcxError};
use crate::ir::{ColumnDef, EnumDef, TableDef};
use crate::parser::compound::{resolve_compound_select_columns, split_compound_branches};
use crate::parser::expr::SqlDialect;
use crate::parser::joins::resolve_select_columns_for_dialect;
use crate::parser::{
    find_from_table_in_sql, mask_sql_string_literals, resolve_returning_columns_in_sql,
    split_column_defs, strip_ident_quotes,
};

#[derive(Debug, Clone)]
pub(crate) struct ParsedCte {
    pub name: String,
    pub explicit_columns: Option<Vec<String>>,
    pub body_start: usize,
    pub body_end: usize,
}

#[derive(Debug, Clone)]
pub(crate) struct ParsedWithClause {
    pub is_recursive: bool,
    pub ctes: Vec<ParsedCte>,
    pub main_start: usize,
}

/// Resolved CTE context for a single query.
#[derive(Debug, Clone)]
pub(crate) struct CteResolution {
    /// Effective table list (base schema tables + virtual CTE tables, with CTEs shadowing same-named tables).
    pub effective_tables: Vec<TableDef>,
    /// Per-CTE `(body_start, body_end, tables_visible_inside_cte)` spans for scoped param inference.
    pub cte_scopes: Vec<(usize, usize, Vec<TableDef>)>,
    /// Byte offset where the main SQL statement starts after the WITH clause.
    pub main_start: usize,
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

/// Read an identifier (bare or quoted with `"..."`, `` `...` ``, or `[...]`).
fn read_ident(sql: &str, pos: usize) -> Option<(String, usize)> {
    let bytes = sql.as_bytes();
    let pos = skip_ws(bytes, pos);
    if pos >= bytes.len() {
        return None;
    }

    match bytes[pos] {
        b'"' | b'`' => {
            let quote = bytes[pos];
            let mut i = pos + 1;
            while i < bytes.len() && bytes[i] != quote {
                i += 1;
            }
            if i >= bytes.len() {
                return None;
            }
            let ident = sql[pos + 1..i].to_string();
            Some((ident, i + 1))
        }
        b'[' => {
            let mut i = pos + 1;
            while i < bytes.len() && bytes[i] != b']' {
                i += 1;
            }
            if i >= bytes.len() {
                return None;
            }
            let ident = sql[pos + 1..i].to_string();
            Some((ident, i + 1))
        }
        b if b.is_ascii_alphabetic() || b == b'_' => {
            let mut i = pos + 1;
            while i < bytes.len() && is_ident_byte(bytes[i]) {
                i += 1;
            }
            Some((sql[pos..i].to_string(), i))
        }
        _ => None,
    }
}

/// Find the matching `)` for an opening `(` at `open_pos` on string-masked SQL.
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

/// Parse a leading `WITH [RECURSIVE] ...` clause from a query if present.
/// Returns `Ok(None)` when the SQL does not start with `WITH`.
pub(crate) fn parse_with_clause(sql: &str, source_file: &str) -> Result<Option<ParsedWithClause>> {
    let masked = mask_sql_string_literals(sql);
    let bytes = masked.as_bytes();
    let mut pos = skip_ws(bytes, 0);

    if !keyword_at(bytes, pos, b"WITH") {
        return Ok(None);
    }
    pos += 4;
    pos = skip_ws(bytes, pos);

    // Optional RECURSIVE keyword
    let is_recursive = if keyword_at(bytes, pos, b"RECURSIVE") {
        pos += 9;
        pos = skip_ws(bytes, pos);
        true
    } else {
        false
    };

    let mut ctes = Vec::new();

    loop {
        let (name, next_pos) = read_ident(&masked, pos).ok_or_else(|| SqlcxError::ParseError {
            file: source_file.to_string(),
            message: "expected CTE name in WITH clause".to_string(),
        })?;
        pos = skip_ws(bytes, next_pos);

        // Optional explicit column list: `cte_name (col1, col2)`
        let explicit_columns = if bytes.get(pos) == Some(&b'(') {
            let close =
                find_matching_paren(&masked, pos).ok_or_else(|| SqlcxError::ParseError {
                    file: source_file.to_string(),
                    message: format!("unclosed column list in CTE `{name}`"),
                })?;
            let cols_raw = &sql[pos + 1..close];
            let cols: Vec<String> = split_column_defs(cols_raw)
                .into_iter()
                .map(|c| strip_ident_quotes(&c).to_lowercase())
                .filter(|c| !c.is_empty())
                .collect();
            pos = skip_ws(bytes, close + 1);
            Some(cols)
        } else {
            None
        };

        // Expect `AS`
        if !keyword_at(bytes, pos, b"AS") {
            return Err(SqlcxError::ParseError {
                file: source_file.to_string(),
                message: format!("expected AS after CTE `{name}`"),
            });
        }
        pos = skip_ws(bytes, pos + 2);

        // Optional Postgres materialization hint: `[NOT] MATERIALIZED`
        if keyword_at(bytes, pos, b"NOT") {
            let after_not = skip_ws(bytes, pos + 3);
            if keyword_at(bytes, after_not, b"MATERIALIZED") {
                pos = skip_ws(bytes, after_not + 12);
            }
        } else if keyword_at(bytes, pos, b"MATERIALIZED") {
            pos = skip_ws(bytes, pos + 12);
        }

        // Expect `(` for CTE body
        if bytes.get(pos) != Some(&b'(') {
            return Err(SqlcxError::ParseError {
                file: source_file.to_string(),
                message: format!("expected `(` to start body of CTE `{name}`"),
            });
        }
        let close = find_matching_paren(&masked, pos).ok_or_else(|| SqlcxError::ParseError {
            file: source_file.to_string(),
            message: format!("unclosed body in CTE `{name}`"),
        })?;

        ctes.push(ParsedCte {
            name: name.to_lowercase(),
            explicit_columns,
            body_start: pos + 1,
            body_end: close,
        });

        pos = skip_ws(bytes, close + 1);
        if bytes.get(pos) == Some(&b',') {
            pos = skip_ws(bytes, pos + 1);
            continue;
        }
        break;
    }

    if pos >= bytes.len() {
        return Err(SqlcxError::ParseError {
            file: source_file.to_string(),
            message: "expected main query statement after WITH clause".to_string(),
        });
    }

    Ok(Some(ParsedWithClause {
        is_recursive,
        ctes,
        main_start: pos,
    }))
}

/// Slice a CTE body up to the first top-level `UNION`, `INTERSECT`, or `EXCEPT`
/// (at parenthesis depth 0) so set-operation / recursive CTEs resolve their output
/// schema from the anchor SELECT branch.
fn first_set_branch(cte_body: &str) -> &str {
    let masked = mask_sql_string_literals(cte_body);
    let bytes = masked.as_bytes();
    let mut depth = 0i32;

    for i in 0..bytes.len() {
        match bytes[i] {
            b'(' => depth += 1,
            b')' => depth = (depth - 1).max(0),
            _ if depth == 0
                && (keyword_at(bytes, i, b"UNION")
                    || keyword_at(bytes, i, b"INTERSECT")
                    || keyword_at(bytes, i, b"EXCEPT")) =>
            {
                return cte_body[..i].trim();
            }
            _ => {}
        }
    }

    cte_body.trim()
}

fn upsert_virtual_table(tables: &mut Vec<TableDef>, virtual_table: TableDef) {
    if let Some(existing) = tables
        .iter_mut()
        .find(|t| t.name.eq_ignore_ascii_case(&virtual_table.name))
    {
        *existing = virtual_table;
    } else {
        tables.push(virtual_table);
    }
}

/// Resolve all CTEs in a query (if any) into virtual `TableDef`s.
/// Returns `Ok(None)` if the query has no leading `WITH` clause.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn resolve_cte_context(
    sql: &str,
    schema_tables: &[TableDef],
    source_file: &str,
    supports_returning: bool,
) -> Result<Option<CteResolution>> {
    resolve_cte_context_for_dialect(
        sql,
        schema_tables,
        &[],
        SqlDialect::Postgres,
        source_file,
        supports_returning,
    )
}

/// Resolve all CTEs in a query with dialect-aware expression and enum inference.
pub(crate) fn resolve_cte_context_for_dialect(
    sql: &str,
    schema_tables: &[TableDef],
    enums: &[EnumDef],
    dialect: SqlDialect,
    source_file: &str,
    supports_returning: bool,
) -> Result<Option<CteResolution>> {
    let Some(parsed) = parse_with_clause(sql, source_file)? else {
        return Ok(None);
    };

    let mut effective_tables = schema_tables.to_vec();
    let mut cte_scopes = Vec::with_capacity(parsed.ctes.len());

    for cte in &parsed.ctes {
        let body = &sql[cte.body_start..cte.body_end];
        let branches = split_compound_branches(body);
        let is_compound = branches.len() > 1;

        let mut resolved_cols: Vec<ColumnDef> = if is_compound && !parsed.is_recursive {
            let (inner_tables, resolved_body) = if let Some(nested) =
                resolve_cte_context_for_dialect(
                    body,
                    &effective_tables,
                    enums,
                    dialect,
                    source_file,
                    supports_returning,
                )? {
                (nested.effective_tables, &body[nested.main_start..])
            } else {
                (effective_tables.clone(), body)
            };
            let first_table = find_from_table_in_sql(resolved_body, &inner_tables);
            resolve_compound_select_columns(
                resolved_body,
                first_table,
                &inner_tables,
                enums,
                dialect,
                source_file,
            )?
        } else {
            let anchor_sql = first_set_branch(body);

            // Support nested WITH inside a CTE body if present.
            let (inner_tables, resolved_anchor_sql) = if let Some(nested) =
                resolve_cte_context_for_dialect(
                    anchor_sql,
                    &effective_tables,
                    enums,
                    dialect,
                    source_file,
                    supports_returning,
                )? {
                (nested.effective_tables, &anchor_sql[nested.main_start..])
            } else {
                (effective_tables.clone(), anchor_sql)
            };

            let anchor_table = find_from_table_in_sql(resolved_anchor_sql, &inner_tables);

            if supports_returning
                && let Some(ret_cols) = resolve_returning_columns_in_sql(
                    resolved_anchor_sql,
                    anchor_table,
                    &inner_tables,
                    enums,
                    dialect,
                    source_file,
                )?
            {
                ret_cols
            } else {
                resolve_select_columns_for_dialect(
                    resolved_anchor_sql,
                    anchor_table,
                    &inner_tables,
                    enums,
                    dialect,
                    source_file,
                )?
            }
        };

        // Materialize each projected column onto the virtual CTE table.
        for (idx, col) in resolved_cols.iter_mut().enumerate() {
            let exposed_name = cte
                .explicit_columns
                .as_ref()
                .and_then(|cols| cols.get(idx))
                .cloned()
                .unwrap_or_else(|| col.alias.clone().unwrap_or_else(|| col.name.clone()))
                .to_lowercase();
            col.name = exposed_name;
            col.alias = None;
            col.source_table = None;
        }

        let virtual_table = TableDef {
            name: cte.name.clone(),
            columns: resolved_cols,
            primary_key: Vec::new(),
            unique_constraints: Vec::new(),
            kind: crate::ir::RelationKind::Table,
        };

        upsert_virtual_table(&mut effective_tables, virtual_table);

        // Save visible tables for param inference inside this CTE (per branch when compound,
        // including the CTE itself so recursive branches referencing it can resolve column types).
        if branches.len() > 1 {
            for b in &branches {
                cte_scopes.push((
                    cte.body_start + b.start,
                    cte.body_start + b.end,
                    effective_tables.clone(),
                ));
            }
        } else {
            cte_scopes.push((cte.body_start, cte.body_end, effective_tables.clone()));
        }
    }

    Ok(Some(CteResolution {
        effective_tables,
        cte_scopes,
        main_start: parsed.main_start,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::{SqlType, SqlTypeCategory};

    fn make_col(name: &str, cat: SqlTypeCategory, nullable: bool) -> ColumnDef {
        ColumnDef {
            name: name.to_string(),
            alias: None,
            source_table: None,
            sql_type: SqlType {
                raw: match cat {
                    SqlTypeCategory::Number => "integer".to_string(),
                    SqlTypeCategory::String => "text".to_string(),
                    SqlTypeCategory::Boolean => "boolean".to_string(),
                    _ => "text".to_string(),
                },
                normalized: match cat {
                    SqlTypeCategory::Number => "integer".to_string(),
                    SqlTypeCategory::String => "text".to_string(),
                    SqlTypeCategory::Boolean => "boolean".to_string(),
                    _ => "text".to_string(),
                },
                category: cat,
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
                    make_col("id", SqlTypeCategory::Number, false),
                    make_col("name", SqlTypeCategory::String, false),
                    make_col("email", SqlTypeCategory::String, false),
                    make_col("org_id", SqlTypeCategory::Number, false),
                    make_col("active", SqlTypeCategory::Boolean, false),
                ],
                primary_key: vec!["id".to_string()],
                unique_constraints: vec![],
                kind: crate::ir::RelationKind::Table,
            },
            TableDef {
                name: "orgs".to_string(),
                columns: vec![
                    make_col("id", SqlTypeCategory::Number, false),
                    make_col("slug", SqlTypeCategory::String, false),
                ],
                primary_key: vec!["id".to_string()],
                unique_constraints: vec![],
                kind: crate::ir::RelationKind::Table,
            },
        ]
    }

    #[test]
    fn parses_single_cte_and_resolves_virtual_table() {
        let tables = sample_tables();
        let sql = "WITH active_users AS (SELECT id, email AS contact_email FROM users WHERE active = true) SELECT id, contact_email FROM active_users;";
        let res = resolve_cte_context(sql, &tables, "q.sql", true)
            .unwrap()
            .unwrap();
        let cte_tbl = res
            .effective_tables
            .iter()
            .find(|t| t.name == "active_users")
            .unwrap();
        assert_eq!(cte_tbl.columns.len(), 2);
        assert_eq!(cte_tbl.columns[0].name, "id");
        assert_eq!(
            cte_tbl.columns[0].sql_type.category,
            SqlTypeCategory::Number
        );
        assert_eq!(cte_tbl.columns[1].name, "contact_email");
        assert_eq!(
            cte_tbl.columns[1].sql_type.category,
            SqlTypeCategory::String
        );
        assert!(sql[res.main_start..].starts_with("SELECT id, contact_email"));
    }

    #[test]
    fn parses_explicit_cte_column_list_and_materialized_hint() {
        let tables = sample_tables();
        let sql = "WITH active_users (uid, contact) AS NOT MATERIALIZED (SELECT id, email FROM users) SELECT uid, contact FROM active_users;";
        let res = resolve_cte_context(sql, &tables, "q.sql", true)
            .unwrap()
            .unwrap();
        let cte_tbl = res
            .effective_tables
            .iter()
            .find(|t| t.name == "active_users")
            .unwrap();
        assert_eq!(cte_tbl.columns[0].name, "uid");
        assert_eq!(
            cte_tbl.columns[0].sql_type.category,
            SqlTypeCategory::Number
        );
        assert_eq!(cte_tbl.columns[1].name, "contact");
        assert_eq!(
            cte_tbl.columns[1].sql_type.category,
            SqlTypeCategory::String
        );
    }

    #[test]
    fn parses_chained_ctes_with_left_join_nullability() {
        let tables = sample_tables();
        let sql = "WITH active AS (SELECT id, name, org_id FROM users WHERE active = true), \
                   enriched AS (SELECT a.id AS user_id, a.name, o.slug FROM active a LEFT JOIN orgs o ON a.org_id = o.id) \
                   SELECT user_id, name, slug FROM enriched;";
        let res = resolve_cte_context(sql, &tables, "q.sql", true)
            .unwrap()
            .unwrap();
        let enriched = res
            .effective_tables
            .iter()
            .find(|t| t.name == "enriched")
            .unwrap();
        assert_eq!(enriched.columns.len(), 3);
        assert_eq!(enriched.columns[0].name, "user_id");
        assert!(!enriched.columns[0].nullable);
        assert_eq!(enriched.columns[2].name, "slug");
        assert!(enriched.columns[2].nullable);
    }

    #[test]
    fn parses_recursive_cte_anchor_branch() {
        let tables = vec![TableDef {
            name: "categories".to_string(),
            columns: vec![
                make_col("id", SqlTypeCategory::Number, false),
                make_col("parent_id", SqlTypeCategory::Number, true),
                make_col("name", SqlTypeCategory::String, false),
            ],
            primary_key: vec!["id".to_string()],
            unique_constraints: vec![],
            kind: crate::ir::RelationKind::Table,
        }];
        let sql = "WITH RECURSIVE tree AS (\
            SELECT id, name FROM categories WHERE parent_id IS NULL \
            UNION ALL \
            SELECT c.id, c.name FROM categories c INNER JOIN tree t ON c.parent_id = t.id\
        ) SELECT id, name FROM tree;";
        let res = resolve_cte_context(sql, &tables, "q.sql", true)
            .unwrap()
            .unwrap();
        let tree = res
            .effective_tables
            .iter()
            .find(|t| t.name == "tree")
            .unwrap();
        assert_eq!(tree.columns.len(), 2);
        assert_eq!(tree.columns[0].name, "id");
        assert_eq!(tree.columns[1].name, "name");
    }

    #[test]
    fn parses_data_modifying_returning_cte() {
        let tables = sample_tables();
        let sql = "WITH inserted AS (INSERT INTO users (name, email, org_id, active) VALUES ($1, $2, $3, true) RETURNING id, email) SELECT id, email FROM inserted;";
        let res = resolve_cte_context(sql, &tables, "q.sql", true)
            .unwrap()
            .unwrap();
        let inserted = res
            .effective_tables
            .iter()
            .find(|t| t.name == "inserted")
            .unwrap();
        assert_eq!(inserted.columns.len(), 2);
        assert_eq!(inserted.columns[0].name, "id");
        assert_eq!(inserted.columns[1].name, "email");
    }

    #[test]
    fn malformed_with_clause_returns_clear_error() {
        let tables = sample_tables();
        let err =
            resolve_cte_context("WITH broken (SELECT 1)", &tables, "q.sql", true).unwrap_err();
        assert!(err.to_string().contains("expected AS"));
    }
}
