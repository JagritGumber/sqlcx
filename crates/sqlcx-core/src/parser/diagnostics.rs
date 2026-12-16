//! Deterministic SQL query diagnostics.
//!
//! Detects:
//! - Unresolved table names (`unresolved_table`)
//! - Unknown column references (`unknown_column`)
//! - Ambiguous unqualified columns in multi-table joins (`ambiguous_column`)
//! - Parameter gaps and out-of-range `@param` overrides (`parameter_gap`)
//!
//! Produces deterministic, sorted, structured [`QueryDiagnostic`] entries and
//! formats clear error messages for the parser and CLI.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::annotations::extract_annotations;
use crate::error::{Result, SqlcxError};
use crate::ir::TableDef;
use crate::parser::compound::split_compound_branches;
use crate::parser::joins::{
    AliasEntry, AliasMap, extract_outer_from_body, extract_select_cols_part, has_outer_join,
    parse_join_clauses, split_as_alias,
};
use crate::parser::{
    extract_insert_cols_and_values, mask_sql_literals_and_quoted_idents, mask_sql_string_literals,
    split_column_defs, strip_ident_quotes,
};

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticCode {
    UnresolvedTable,
    UnknownColumn,
    AmbiguousColumn,
    ParameterGap,
}

impl DiagnosticCode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::UnresolvedTable => "unresolved_table",
            Self::UnknownColumn => "unknown_column",
            Self::AmbiguousColumn => "ambiguous_column",
            Self::ParameterGap => "parameter_gap",
        }
    }
}

impl fmt::Display for DiagnosticCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct QueryDiagnostic {
    pub code: DiagnosticCode,
    pub file: String,
    pub query: String,
    pub message: String,
}

impl fmt::Display for QueryDiagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "[{}] query `{}`: {}",
            self.code, self.query, self.message
        )
    }
}

static INSERT_TARGET_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?is)^\s*INSERT\s+(?:(?:OR\s+(?:REPLACE|IGNORE|ABORT|FAIL|ROLLBACK)|IGNORE)\s+)?INTO\s+(?:(?:[`"\[]?[A-Za-z_][A-Za-z0-9_]*[`"\]]?)\.)?([`"\[]?[A-Za-z_][A-Za-z0-9_]*[`"\]]?)"#,
    )
    .unwrap()
});

static UPDATE_TARGET_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?is)^\s*UPDATE\s+(?:ONLY\s+)?(?:(?:[`"\[]?[A-Za-z_][A-Za-z0-9_]*[`"\]]?)\.)?([`"\[]?[A-Za-z_][A-Za-z0-9_]*[`"\]]?)"#,
    )
    .unwrap()
});

static DELETE_TARGET_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?is)^\s*DELETE\s+FROM\s+(?:ONLY\s+)?(?:(?:[`"\[]?[A-Za-z_][A-Za-z0-9_]*[`"\]]?)\.)?([`"\[]?[A-Za-z_][A-Za-z0-9_]*[`"\]]?)"#,
    )
    .unwrap()
});

static FROM_FIRST_TABLE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?is)^\s*(?:(?:[`"\[]?[A-Za-z_][A-Za-z0-9_]*[`"\]]?)\.)?([`"\[]?[A-Za-z_][A-Za-z0-9_]*[`"\]]?)"#,
    )
    .unwrap()
});

static JOIN_TABLE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)\bJOIN\s+(?:(?:[`"\[]?[A-Za-z_][A-Za-z0-9_]*[`"\]]?)\.)?([`"\[]?[A-Za-z_][A-Za-z0-9_]*[`"\]]?)"#,
    )
    .unwrap()
});

static RETURNING_CLAUSE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bRETURNING\s+([\s\S]+?)(?:;?\s*)$").unwrap());

static QUALIFIED_IDENT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"([`"\[]?[A-Za-z_][A-Za-z0-9_]*[`"\]]?)\s*\.\s*([`"\[]?[A-Za-z_][A-Za-z0-9_]*[`"\]]?|\*)"#,
    )
    .unwrap()
});

static BARE_WHERE_CMP_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)(?:^|[\s(])([`"\[]?[A-Za-z_][A-Za-z0-9_]*[`"\]]?)\s*(?:=|!=|<>|<=?|>=?|\b(?:NOT\s+)?(?:I?LIKE|IN|IS|BETWEEN)\b)"#,
    )
    .unwrap()
});

static SET_ASSIGN_COL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"^\s*([`"\[]?[A-Za-z_][A-Za-z0-9_]*[`"\]]?)\s*="#).unwrap());

const SQL_KEYWORDS: &[&str] = &[
    "all",
    "and",
    "any",
    "as",
    "asc",
    "between",
    "by",
    "case",
    "cast",
    "current_date",
    "current_time",
    "current_timestamp",
    "default",
    "desc",
    "distinct",
    "else",
    "end",
    "except",
    "exists",
    "false",
    "from",
    "group",
    "having",
    "ilike",
    "in",
    "inner",
    "intersect",
    "into",
    "is",
    "join",
    "left",
    "like",
    "limit",
    "localtime",
    "localtimestamp",
    "not",
    "null",
    "offset",
    "on",
    "or",
    "order",
    "outer",
    "returning",
    "right",
    "select",
    "set",
    "some",
    "then",
    "true",
    "union",
    "update",
    "using",
    "values",
    "when",
    "where",
];

fn is_sql_keyword(word: &str) -> bool {
    let lower = word.to_lowercase();
    SQL_KEYWORDS.contains(&lower.as_str())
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

fn is_simple_bare_ident(s: &str) -> bool {
    let trimmed = s.trim();
    if trimmed.is_empty()
        || trimmed.contains('.')
        || trimmed.contains('(')
        || trimmed.contains(')')
        || trimmed.contains(' ')
        || trimmed.contains(':')
    {
        return false;
    }
    let clean = strip_ident_quotes(trimmed);
    if clean.is_empty() {
        return false;
    }
    let mut chars = clean.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_alphabetic() || first == '_') && chars.all(|c| c.is_alphanumeric() || c == '_')
}

fn push_diag(
    out: &mut Vec<QueryDiagnostic>,
    code: DiagnosticCode,
    file: &str,
    query: &str,
    message: String,
) {
    out.push(QueryDiagnostic {
        code,
        file: file.to_string(),
        query: query.to_string(),
        message,
    });
}

fn check_parameter_gaps(
    query_name: &str,
    comments: &str,
    param_indices: &[u32],
    check_dollar_gaps: bool,
    source_file: &str,
    out: &mut Vec<QueryDiagnostic>,
) {
    if check_dollar_gaps && !param_indices.is_empty() {
        let max_idx = *param_indices.iter().max().unwrap_or(&0);
        let missing: Vec<String> = (1..=max_idx)
            .filter(|i| !param_indices.contains(i))
            .map(|i| format!("${i}"))
            .collect();
        if !missing.is_empty() {
            let found: Vec<String> = param_indices.iter().map(|i| format!("${i}")).collect();
            push_diag(
                out,
                DiagnosticCode::ParameterGap,
                source_file,
                query_name,
                format!(
                    "parameter gap detected: missing {} (query references {})",
                    missing.join(", "),
                    found.join(", ")
                ),
            );
        }
    }

    let (_, ann) = extract_annotations(comments);
    let mut override_indices: Vec<u32> = ann.param_overrides.keys().copied().collect();
    override_indices.sort();
    for idx in override_indices {
        if !param_indices.contains(&idx) {
            push_diag(
                out,
                DiagnosticCode::ParameterGap,
                source_file,
                query_name,
                format!(
                    "@param ${idx} annotation references missing parameter ${idx} (query has {} parameter(s))",
                    param_indices.len()
                ),
            );
        }
    }
}

fn find_table<'a>(tables: &'a [TableDef], name: &str) -> Option<&'a TableDef> {
    tables
        .iter()
        .rev()
        .find(|t| t.name.eq_ignore_ascii_case(name))
}

fn extract_clause_at_depth0<'a>(
    masked_sql: &'a str,
    start_kw: &[u8],
    stop_kws: &[&[u8]],
) -> Option<&'a str> {
    let scan = mask_sql_literals_and_quoted_idents(masked_sql);
    let bytes = scan.as_bytes();
    let mut depth = 0i32;
    let mut clause_start = None;

    for i in 0..bytes.len() {
        match bytes[i] {
            b'(' => depth += 1,
            b')' => depth = (depth - 1).max(0),
            _ if depth == 0 && keyword_at(bytes, i, start_kw) => {
                clause_start = Some(i + start_kw.len());
                break;
            }
            _ => {}
        }
    }

    let start = clause_start?;
    let mut end = bytes.len();
    depth = 0;

    for i in start..bytes.len() {
        match bytes[i] {
            b'(' => depth += 1,
            b')' => depth = (depth - 1).max(0),
            b';' if depth == 0 => {
                end = i;
                break;
            }
            _ if depth == 0 && stop_kws.iter().any(|kw| keyword_at(bytes, i, kw)) => {
                end = i;
                break;
            }
            _ => {}
        }
    }

    Some(masked_sql[start..end].trim())
}

/// Mask parenthesized segments (depth > 0) with spaces so depth-0 scanners do not inspect
/// subquery contents or function argument lists when looking for top-level bare identifiers.
fn mask_nested_parens(masked_sql: &str) -> String {
    let mut out = String::with_capacity(masked_sql.len());
    let mut depth = 0i32;
    for ch in masked_sql.chars() {
        match ch {
            '(' => {
                depth += 1;
                out.push('(');
            }
            ')' => {
                depth = (depth - 1).max(0);
                out.push(')');
            }
            _ if depth > 0 => {
                for _ in 0..ch.len_utf8() {
                    out.push(' ');
                }
            }
            _ => out.push(ch),
        }
    }
    out
}

fn unique_joined_tables<'a>(alias_map: &'a AliasMap<'a>) -> Vec<(String, AliasEntry<'a>)> {
    // Group qualifiers per distinct TableDef pointer, preferring shorter alias for suggestions.
    let mut by_ptr: BTreeMap<usize, (String, AliasEntry<'a>)> = BTreeMap::new();
    for (qual, entry) in alias_map.qualifiers_and_entries() {
        let ptr = entry.table as *const TableDef as usize;
        by_ptr
            .entry(ptr)
            .and_modify(|(best_q, _)| {
                if qual.len() < best_q.len()
                    || (qual.len() == best_q.len() && qual < best_q.as_str())
                {
                    *best_q = qual.to_string();
                }
            })
            .or_insert_with(|| (qual.to_string(), entry));
    }
    let mut result: Vec<(String, AliasEntry<'a>)> = by_ptr.into_values().collect();
    result.sort_by(|a, b| a.1.table.name.cmp(&b.1.table.name));
    result
}

fn check_qualified_refs_in_clause(
    clause_masked: &str,
    alias_map: &AliasMap<'_>,
    query_name: &str,
    source_file: &str,
    out: &mut Vec<QueryDiagnostic>,
) {
    let bytes = clause_masked.as_bytes();
    for cap in QUALIFIED_IDENT_RE.captures_iter(clause_masked) {
        let m = cap.get(0).unwrap();
        // Skip function-like `schema.func(...)`
        let after = m.end();
        let mut ws = after;
        while ws < bytes.len() && bytes[ws].is_ascii_whitespace() {
            ws += 1;
        }
        if bytes.get(ws) == Some(&b'(') {
            continue;
        }

        let qual = strip_ident_quotes(&cap[1]);
        let col_raw = cap[2].trim();
        if col_raw == "*" {
            continue;
        }
        let col = strip_ident_quotes(col_raw);
        if let Some(entry) = alias_map.lookup_entry(qual)
            && !entry
                .table
                .columns
                .iter()
                .any(|c| c.name.eq_ignore_ascii_case(col))
        {
            push_diag(
                out,
                DiagnosticCode::UnknownColumn,
                source_file,
                query_name,
                format!(
                    "column `{col}` not found on table `{}` (qualifier `{qual}`)",
                    entry.table.name
                ),
            );
        }
    }
}

fn check_unqualified_col_in_join(
    col_name: &str,
    alias_map: &AliasMap<'_>,
    query_name: &str,
    source_file: &str,
    context: &str,
    out: &mut Vec<QueryDiagnostic>,
) {
    let tables = unique_joined_tables(alias_map);
    let matching: Vec<&(String, AliasEntry<'_>)> = tables
        .iter()
        .filter(|(_, e)| {
            e.table
                .columns
                .iter()
                .any(|c| c.name.eq_ignore_ascii_case(col_name))
        })
        .collect();

    if matching.len() > 1 {
        let table_names: Vec<&str> = matching
            .iter()
            .map(|(_, e)| e.table.name.as_str())
            .collect();
        let suggestions: Vec<String> = matching
            .iter()
            .map(|(q, _)| format!("`{q}.{col_name}`"))
            .collect();
        push_diag(
            out,
            DiagnosticCode::AmbiguousColumn,
            source_file,
            query_name,
            format!(
                "unqualified column `{col_name}` in {context} is ambiguous across joined tables ({}); qualify it as {}",
                table_names.join(", "),
                suggestions.join(" or ")
            ),
        );
    } else if matching.is_empty() {
        let table_names: Vec<&str> = tables.iter().map(|(_, e)| e.table.name.as_str()).collect();
        push_diag(
            out,
            DiagnosticCode::UnknownColumn,
            source_file,
            query_name,
            format!(
                "column `{col_name}` in {context} not found in any joined table ({})",
                table_names.join(", ")
            ),
        );
    }
}

fn validate_single_statement(
    stmt_sql: &str,
    effective_tables: &[TableDef],
    query_name: &str,
    source_file: &str,
    out: &mut Vec<QueryDiagnostic>,
) {
    let masked = mask_sql_string_literals(stmt_sql);
    let trimmed = masked.trim();
    if trimmed.is_empty() {
        return;
    }

    // 1. Check DML target tables (INSERT INTO, UPDATE, DELETE FROM)
    if let Some(cap) = INSERT_TARGET_RE.captures(trimmed) {
        let tbl_name = strip_ident_quotes(&cap[1]);
        let Some(table) = find_table(effective_tables, tbl_name) else {
            push_diag(
                out,
                DiagnosticCode::UnresolvedTable,
                source_file,
                query_name,
                format!("table `{tbl_name}` referenced in INSERT INTO is not defined in schema"),
            );
            return;
        };

        // Check INSERT column list
        if let Some((cols, _)) = extract_insert_cols_and_values(&masked) {
            for col in cols {
                if !table
                    .columns
                    .iter()
                    .any(|c| c.name.eq_ignore_ascii_case(&col))
                {
                    push_diag(
                        out,
                        DiagnosticCode::UnknownColumn,
                        source_file,
                        query_name,
                        format!(
                            "column `{col}` not found on table `{}` in INSERT column list",
                            table.name
                        ),
                    );
                }
            }
        }

        // Check upsert clauses (ON CONFLICT ... / ON DUPLICATE KEY UPDATE ...)
        if let Some(upsert) = crate::parser::upsert::parse_upsert(&masked) {
            for col in &upsert.conflict_columns {
                if !table
                    .columns
                    .iter()
                    .any(|c| c.name.eq_ignore_ascii_case(col))
                {
                    push_diag(
                        out,
                        DiagnosticCode::UnknownColumn,
                        source_file,
                        query_name,
                        format!(
                            "column `{col}` not found on table `{}` in ON CONFLICT target",
                            table.name
                        ),
                    );
                }
            }
            for assign in &upsert.assignments {
                if !table
                    .columns
                    .iter()
                    .any(|c| c.name.eq_ignore_ascii_case(&assign.column))
                {
                    push_diag(
                        out,
                        DiagnosticCode::UnknownColumn,
                        source_file,
                        query_name,
                        format!(
                            "column `{}` not found on table `{}` in upsert UPDATE clause",
                            assign.column, table.name
                        ),
                    );
                }
            }
            let mut upsert_aliases = AliasMap::new();
            upsert_aliases.insert(&table.name, table);
            upsert_aliases.insert("excluded", table);
            if let Some(ref alias) = upsert.target_alias {
                upsert_aliases.insert(alias, table);
            }
            for (_, w_clause) in [&upsert.conflict_where, &upsert.update_where]
                .into_iter()
                .flatten()
            {
                let where_depth0 = mask_nested_parens(w_clause);
                check_qualified_refs_in_clause(
                    &where_depth0,
                    &upsert_aliases,
                    query_name,
                    source_file,
                    out,
                );
                let without_qualified = QUALIFIED_IDENT_RE.replace_all(&where_depth0, " ");
                for cap in BARE_WHERE_CMP_RE.captures_iter(&without_qualified) {
                    let ident = strip_ident_quotes(&cap[1]);
                    if is_sql_keyword(ident) {
                        continue;
                    }
                    if !table
                        .columns
                        .iter()
                        .any(|c| c.name.eq_ignore_ascii_case(ident))
                    {
                        push_diag(
                            out,
                            DiagnosticCode::UnknownColumn,
                            source_file,
                            query_name,
                            format!(
                                "column `{ident}` not found on table `{}` in upsert WHERE clause",
                                table.name
                            ),
                        );
                    }
                }
            }
        }

        // Check RETURNING clause
        validate_returning_clause(stmt_sql, table, query_name, source_file, out);
        return;
    }

    if let Some(cap) = UPDATE_TARGET_RE.captures(trimmed) {
        let tbl_name = strip_ident_quotes(&cap[1]);
        let Some(table) = find_table(effective_tables, tbl_name) else {
            push_diag(
                out,
                DiagnosticCode::UnresolvedTable,
                source_file,
                query_name,
                format!("table `{tbl_name}` referenced in UPDATE is not defined in schema"),
            );
            return;
        };

        // Check SET assigned columns
        if let Some(set_clause) =
            extract_clause_at_depth0(&masked, b"SET", &[b"FROM", b"WHERE", b"RETURNING"])
        {
            for assignment in split_column_defs(set_clause) {
                if let Some(c) = SET_ASSIGN_COL_RE.captures(&assignment) {
                    let col = strip_ident_quotes(&c[1]);
                    if !table
                        .columns
                        .iter()
                        .any(|tc| tc.name.eq_ignore_ascii_case(col))
                    {
                        push_diag(
                            out,
                            DiagnosticCode::UnknownColumn,
                            source_file,
                            query_name,
                            format!(
                                "column `{col}` not found on table `{}` in UPDATE SET clause",
                                table.name
                            ),
                        );
                    }
                }
            }
        }

        validate_where_single_table(&masked, table, query_name, source_file, out);
        validate_returning_clause(stmt_sql, table, query_name, source_file, out);
        return;
    }

    if let Some(cap) = DELETE_TARGET_RE.captures(trimmed) {
        let tbl_name = strip_ident_quotes(&cap[1]);
        let Some(table) = find_table(effective_tables, tbl_name) else {
            push_diag(
                out,
                DiagnosticCode::UnresolvedTable,
                source_file,
                query_name,
                format!("table `{tbl_name}` referenced in DELETE FROM is not defined in schema"),
            );
            return;
        };

        validate_where_single_table(&masked, table, query_name, source_file, out);
        validate_returning_clause(stmt_sql, table, query_name, source_file, out);
        return;
    }

    // 2. SELECT statement: validate FROM/JOIN tables, SELECT columns, and WHERE clause
    let Some(from_body) = extract_outer_from_body(&masked) else {
        return;
    };
    if from_body.is_empty() || from_body.starts_with('(') {
        return;
    }

    // Check unresolved tables in FROM and JOINs
    let mut unresolved_found = false;
    if let Some(cap) = FROM_FIRST_TABLE_RE.captures(from_body) {
        let base_tbl = strip_ident_quotes(&cap[1]);
        if !base_tbl.is_empty()
            && !is_sql_keyword(base_tbl)
            && find_table(effective_tables, base_tbl).is_none()
        {
            unresolved_found = true;
            push_diag(
                out,
                DiagnosticCode::UnresolvedTable,
                source_file,
                query_name,
                format!("table `{base_tbl}` referenced in FROM is not defined in schema"),
            );
        }
    }

    let from_depth0 = mask_nested_parens(from_body);
    for cap in JOIN_TABLE_RE.captures_iter(&from_depth0) {
        let join_tbl = strip_ident_quotes(&cap[1]);
        if !join_tbl.is_empty()
            && !is_sql_keyword(join_tbl)
            && find_table(effective_tables, join_tbl).is_none()
        {
            unresolved_found = true;
            push_diag(
                out,
                DiagnosticCode::UnresolvedTable,
                source_file,
                query_name,
                format!("table `{join_tbl}` referenced in JOIN is not defined in schema"),
            );
        }
    }

    if unresolved_found {
        return;
    }

    let Ok(alias_map) = parse_join_clauses(stmt_sql, effective_tables, source_file) else {
        return;
    };

    let multi_table = has_outer_join(stmt_sql);
    let single_table = if !multi_table {
        FROM_FIRST_TABLE_RE
            .captures(from_body)
            .and_then(|c| find_table(effective_tables, strip_ident_quotes(&c[1])))
    } else {
        None
    };

    // Check SELECT column list for bare unknown or ambiguous columns
    if let Some(cols_part) = extract_select_cols_part(stmt_sql) {
        let cols_trimmed = cols_part.trim();
        if cols_trimmed != "*" {
            for item in split_column_defs(cols_trimmed) {
                let (lhs, _) = split_as_alias(&item);
                if is_simple_bare_ident(lhs) {
                    let ident = strip_ident_quotes(lhs);
                    if is_sql_keyword(ident) {
                        continue;
                    }
                    if multi_table {
                        check_unqualified_col_in_join(
                            ident,
                            &alias_map,
                            query_name,
                            source_file,
                            "SELECT clause",
                            out,
                        );
                    } else if let Some(tbl) = single_table
                        && !tbl
                            .columns
                            .iter()
                            .any(|c| c.name.eq_ignore_ascii_case(ident))
                    {
                        push_diag(
                            out,
                            DiagnosticCode::UnknownColumn,
                            source_file,
                            query_name,
                            format!(
                                "column `{ident}` not found on table `{}` in SELECT clause",
                                tbl.name
                            ),
                        );
                    }
                }
            }
        }
    }

    // Check qualified column references in ON clauses (inside FROM body)
    if multi_table {
        check_qualified_refs_in_clause(&from_depth0, &alias_map, query_name, source_file, out);
    }

    // Check WHERE clause (depth 0 only, ignoring subquery internals)
    if let Some(where_clause) = extract_clause_at_depth0(
        &masked,
        b"WHERE",
        &[
            b"GROUP",
            b"HAVING",
            b"ORDER",
            b"LIMIT",
            b"OFFSET",
            b"FETCH",
            b"UNION",
            b"INTERSECT",
            b"EXCEPT",
            b"RETURNING",
        ],
    ) {
        let where_depth0 = mask_nested_parens(where_clause);
        check_qualified_refs_in_clause(&where_depth0, &alias_map, query_name, source_file, out);

        // Remove `qual.col` tokens before checking bare unqualified comparisons
        let without_qualified = QUALIFIED_IDENT_RE.replace_all(&where_depth0, " ");
        for cap in BARE_WHERE_CMP_RE.captures_iter(&without_qualified) {
            let ident = strip_ident_quotes(&cap[1]);
            if is_sql_keyword(ident) {
                continue;
            }
            if multi_table {
                check_unqualified_col_in_join(
                    ident,
                    &alias_map,
                    query_name,
                    source_file,
                    "WHERE clause",
                    out,
                );
            } else if let Some(tbl) = single_table
                && !tbl
                    .columns
                    .iter()
                    .any(|c| c.name.eq_ignore_ascii_case(ident))
            {
                push_diag(
                    out,
                    DiagnosticCode::UnknownColumn,
                    source_file,
                    query_name,
                    format!(
                        "column `{ident}` not found on table `{}` in WHERE clause",
                        tbl.name
                    ),
                );
            }
        }
    }
}

fn validate_where_single_table(
    masked: &str,
    table: &TableDef,
    query_name: &str,
    source_file: &str,
    out: &mut Vec<QueryDiagnostic>,
) {
    let Some(where_clause) = extract_clause_at_depth0(masked, b"WHERE", &[b"RETURNING", b"LIMIT"])
    else {
        return;
    };
    let where_depth0 = mask_nested_parens(where_clause);
    let mut alias_map = AliasMap::new();
    alias_map.insert(&table.name, table);
    check_qualified_refs_in_clause(&where_depth0, &alias_map, query_name, source_file, out);

    let without_qualified = QUALIFIED_IDENT_RE.replace_all(&where_depth0, " ");
    for cap in BARE_WHERE_CMP_RE.captures_iter(&without_qualified) {
        let ident = strip_ident_quotes(&cap[1]);
        if is_sql_keyword(ident) {
            continue;
        }
        if !table
            .columns
            .iter()
            .any(|c| c.name.eq_ignore_ascii_case(ident))
        {
            push_diag(
                out,
                DiagnosticCode::UnknownColumn,
                source_file,
                query_name,
                format!(
                    "column `{ident}` not found on table `{}` in WHERE clause",
                    table.name
                ),
            );
        }
    }
}

fn validate_returning_clause(
    stmt_sql: &str,
    table: &TableDef,
    query_name: &str,
    source_file: &str,
    out: &mut Vec<QueryDiagnostic>,
) {
    let Some(cap) = RETURNING_CLAUSE_RE.captures(stmt_sql) else {
        return;
    };
    let cols_part = cap[1].trim();
    if cols_part == "*" {
        return;
    }
    let masked = mask_sql_string_literals(stmt_sql);
    let target_alias = crate::parser::upsert::extract_insert_target_alias(&masked);
    let mut alias_map = AliasMap::new();
    alias_map.insert(&table.name, table);
    if let Some(ref alias) = target_alias {
        alias_map.insert(alias, table);
    }

    for item in split_column_defs(cols_part) {
        let (lhs, _) = split_as_alias(&item);
        let lhs_trimmed = lhs.trim();
        if lhs_trimmed == "*" || lhs_trimmed.ends_with(".*") {
            continue;
        }
        if is_simple_bare_ident(lhs_trimmed) {
            let ident = strip_ident_quotes(lhs_trimmed);
            if is_sql_keyword(ident) {
                continue;
            }
            if !table
                .columns
                .iter()
                .any(|c| c.name.eq_ignore_ascii_case(ident))
            {
                push_diag(
                    out,
                    DiagnosticCode::UnknownColumn,
                    source_file,
                    query_name,
                    format!(
                        "column `{ident}` not found on table `{}` in RETURNING clause",
                        table.name
                    ),
                );
            }
        } else {
            check_qualified_refs_in_clause(lhs_trimmed, &alias_map, query_name, source_file, out);
        }
    }
}

/// Collect deterministic diagnostics for a parsed query block (including CTE scopes,
/// compound query branches, and parameter indices).
#[allow(clippy::too_many_arguments)]
pub fn collect_query_diagnostics(
    query_name: &str,
    comments: &str,
    main_sql: &str,
    cte_scopes: &[(usize, usize, Vec<TableDef>)],
    full_sql: &str,
    effective_tables: &[TableDef],
    param_indices: &[u32],
    check_dollar_gaps: bool,
    source_file: &str,
) -> Vec<QueryDiagnostic> {
    let mut diagnostics = Vec::new();

    check_parameter_gaps(
        query_name,
        comments,
        param_indices,
        check_dollar_gaps,
        source_file,
        &mut diagnostics,
    );

    for (start, end, scope_tables) in cte_scopes {
        let cte_sql = &full_sql[*start..*end];
        let branches = split_compound_branches(cte_sql);
        if branches.len() > 1 {
            for b in branches {
                validate_single_statement(
                    &cte_sql[b.start..b.end],
                    scope_tables,
                    query_name,
                    source_file,
                    &mut diagnostics,
                );
            }
        } else {
            validate_single_statement(
                cte_sql,
                scope_tables,
                query_name,
                source_file,
                &mut diagnostics,
            );
        }
    }

    let main_branches = split_compound_branches(main_sql);
    if main_branches.len() > 1 {
        for b in main_branches {
            validate_single_statement(
                &main_sql[b.start..b.end],
                effective_tables,
                query_name,
                source_file,
                &mut diagnostics,
            );
        }
    } else {
        validate_single_statement(
            main_sql,
            effective_tables,
            query_name,
            source_file,
            &mut diagnostics,
        );
    }

    // Deterministic sort and deduplication
    diagnostics.sort_by(|a, b| {
        a.code
            .cmp(&b.code)
            .then_with(|| a.query.cmp(&b.query))
            .then_with(|| a.message.cmp(&b.message))
    });
    let mut seen: HashSet<(DiagnosticCode, String)> = HashSet::new();
    diagnostics.retain(|d| seen.insert((d.code, d.message.clone())));

    diagnostics
}

/// Validate a query and return a structured `SqlcxError::ParseError` if any diagnostics fire.
#[allow(clippy::too_many_arguments)]
pub fn ensure_query_diagnostics_clean(
    query_name: &str,
    comments: &str,
    main_sql: &str,
    cte_scopes: &[(usize, usize, Vec<TableDef>)],
    full_sql: &str,
    effective_tables: &[TableDef],
    param_indices: &[u32],
    check_dollar_gaps: bool,
    source_file: &str,
) -> Result<()> {
    let diags = collect_query_diagnostics(
        query_name,
        comments,
        main_sql,
        cte_scopes,
        full_sql,
        effective_tables,
        param_indices,
        check_dollar_gaps,
        source_file,
    );

    if diags.is_empty() {
        return Ok(());
    }

    let message = diags
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("; ");

    Err(SqlcxError::ParseError {
        file: source_file.to_string(),
        message,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::{ColumnDef, SqlType, SqlTypeCategory};

    fn col(name: &str, raw: &str, cat: SqlTypeCategory) -> ColumnDef {
        ColumnDef {
            name: name.to_string(),
            alias: None,
            source_table: None,
            sql_type: SqlType {
                raw: raw.to_string(),
                normalized: raw.to_lowercase(),
                category: cat,
                element_type: None,
                enum_name: None,
                enum_values: None,
                json_shape: None,
            },
            nullable: false,
            has_default: false,
        }
    }

    fn sample_tables() -> Vec<TableDef> {
        vec![
            TableDef {
                name: "users".to_string(),
                columns: vec![
                    col("id", "integer", SqlTypeCategory::Number),
                    col("name", "text", SqlTypeCategory::String),
                    col("email", "text", SqlTypeCategory::String),
                    col("org_id", "integer", SqlTypeCategory::Number),
                ],
                primary_key: vec!["id".to_string()],
                unique_constraints: vec![],
                kind: crate::ir::RelationKind::Table,
            },
            TableDef {
                name: "orgs".to_string(),
                columns: vec![
                    col("id", "integer", SqlTypeCategory::Number),
                    col("name", "text", SqlTypeCategory::String),
                    col("slug", "text", SqlTypeCategory::String),
                ],
                primary_key: vec!["id".to_string()],
                unique_constraints: vec![],
                kind: crate::ir::RelationKind::Table,
            },
        ]
    }

    #[test]
    fn detects_unresolved_table_in_select_insert_update_delete_and_join() {
        let tables = sample_tables();
        for (name, sql) in [
            ("BadSelect", "SELECT id FROM ghost_users WHERE id = $1"),
            (
                "BadJoin",
                "SELECT u.id FROM users u JOIN ghost_orgs g ON u.org_id = g.id",
            ),
            ("BadInsert", "INSERT INTO ghost_users (name) VALUES ($1)"),
            (
                "BadUpdate",
                "UPDATE ghost_users SET name = $1 WHERE id = $2",
            ),
            ("BadDelete", "DELETE FROM ghost_users WHERE id = $1"),
        ] {
            let diags =
                collect_query_diagnostics(name, "", sql, &[], sql, &tables, &[1], false, "q.sql");
            assert_eq!(diags.len(), 1, "query={name}, diags={diags:?}");
            assert_eq!(diags[0].code, DiagnosticCode::UnresolvedTable);
            assert!(diags[0].to_string().contains("[unresolved_table]"));
            assert!(diags[0].message.contains("ghost_"));
        }
    }

    #[test]
    fn detects_unknown_columns_across_select_where_insert_update_and_returning() {
        let tables = sample_tables();
        for (name, sql, expected_col) in [
            ("BadSelectCol", "SELECT id, phantom FROM users", "phantom"),
            (
                "BadWhereCol",
                "SELECT id FROM users WHERE ghost_col = $1",
                "ghost_col",
            ),
            (
                "BadQualWhere",
                "SELECT u.id FROM users u WHERE u.ghost_col = $1",
                "ghost_col",
            ),
            (
                "BadInsertCol",
                "INSERT INTO users (name, nonexistent) VALUES ($1, $2)",
                "nonexistent",
            ),
            (
                "BadUpdateCol",
                "UPDATE users SET missing_field = $1 WHERE id = $2",
                "missing_field",
            ),
            (
                "BadReturningCol",
                "INSERT INTO users (name, email, org_id) VALUES ($1, $2, $3) RETURNING bogus_col",
                "bogus_col",
            ),
        ] {
            let diags =
                collect_query_diagnostics(name, "", sql, &[], sql, &tables, &[], false, "q.sql");
            assert!(!diags.is_empty(), "expected diagnostic for {name}");
            assert_eq!(diags[0].code, DiagnosticCode::UnknownColumn);
            assert!(diags[0].to_string().contains("[unknown_column]"));
            assert!(diags[0].message.contains(expected_col));
        }
    }

    #[test]
    fn detects_ambiguous_unqualified_columns_in_joins_deterministically() {
        let tables = sample_tables();
        let sql =
            "SELECT id, o.slug FROM users u INNER JOIN orgs o ON u.org_id = o.id WHERE name = $1";
        let diags = collect_query_diagnostics(
            "AmbiguousJoin",
            "",
            sql,
            &[],
            sql,
            &tables,
            &[1],
            true,
            "q.sql",
        );
        assert_eq!(diags.len(), 2, "diags={diags:?}");
        assert!(
            diags
                .iter()
                .all(|d| d.code == DiagnosticCode::AmbiguousColumn)
        );
        assert!(diags[0].message.contains("`id`"));
        assert!(diags[0].message.contains("orgs, users"));
        assert!(diags[0].message.contains("`o.id` or `u.id`"));
        assert!(diags[1].message.contains("`name`"));
    }

    #[test]
    fn detects_parameter_gaps_and_out_of_range_param_annotations() {
        let tables = sample_tables();
        let sql = "SELECT id FROM users WHERE id = $1 AND email = $3";
        let diags = collect_query_diagnostics(
            "GapQuery",
            "",
            sql,
            &[],
            sql,
            &tables,
            &[1, 3],
            true,
            "q.sql",
        );
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].code, DiagnosticCode::ParameterGap);
        assert!(diags[0].message.contains("missing $2"));
        assert!(diags[0].message.contains("$1, $3"));

        // Out-of-range @param annotation on MySQL/SQLite positional query
        let comments = "-- name: BadOverride :one\n-- @param $3 extra\n";
        let diags2 = collect_query_diagnostics(
            "BadOverride",
            comments,
            "SELECT id FROM users WHERE id = ?",
            &[],
            "SELECT id FROM users WHERE id = ?",
            &tables,
            &[1],
            false,
            "q.sql",
        );
        assert_eq!(diags2.len(), 1);
        assert_eq!(diags2[0].code, DiagnosticCode::ParameterGap);
        assert!(diags2[0].message.contains("@param $3"));
    }

    #[test]
    fn valid_queries_produce_zero_diagnostics() {
        let tables = sample_tables();
        let sql = "SELECT u.id AS user_id, o.slug FROM users u LEFT JOIN orgs o ON u.org_id = o.id WHERE u.id = $1 AND o.slug = $2";
        let diags = collect_query_diagnostics(
            "ValidJoin",
            "-- name: ValidJoin :many\n-- @param $1 user_id\n-- @param $2 org_slug\n",
            sql,
            &[],
            sql,
            &tables,
            &[1, 2],
            true,
            "q.sql",
        );
        assert!(diags.is_empty(), "unexpected diagnostics: {diags:?}");
    }
}
