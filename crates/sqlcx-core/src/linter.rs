//! Deterministic offline SQL query and schema linter.
//!
//! Detects:
//! - Missing `WHERE` clause on `UPDATE` and `DELETE` statements (`missing_where_clause`)
//! - Unqualified `SELECT *` across multi-table `JOIN`s (`select_star_join`)
//! - Duplicate parameter names from `@param` overrides or repeated column bindings (`duplicate_param_name`)
//! - Schema tables never referenced by any query (`unused_table`)
//! - Columns on referenced tables never used by any query (`unused_column`)

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::error::Result;
use crate::ir::{QueryDef, SqlcxIR, TableDef};
use crate::parser::compound::split_compound_branches;
use crate::parser::joins::{
    extract_outer_from_body, extract_select_cols_part, has_outer_join, parse_join_clauses,
};
use crate::parser::{
    extract_subquery_spans, mask_sql_literals_and_quoted_idents, mask_sql_string_literals,
    resolve_parser, split_column_defs, split_query_blocks, strip_ident_quotes,
};

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[serde(rename_all = "lowercase")]
pub enum LintSeverity {
    Error,
    Warning,
}

impl LintSeverity {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warning => "warning",
        }
    }
}

impl fmt::Display for LintSeverity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[serde(rename_all = "snake_case")]
pub enum LintRule {
    MissingWhereClause,
    SelectStarJoin,
    DuplicateParamName,
    UnusedTable,
    UnusedColumn,
}

impl LintRule {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::MissingWhereClause => "missing_where_clause",
            Self::SelectStarJoin => "select_star_join",
            Self::DuplicateParamName => "duplicate_param_name",
            Self::UnusedTable => "unused_table",
            Self::UnusedColumn => "unused_column",
        }
    }
}

impl fmt::Display for LintRule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LintFinding {
    pub rule: LintRule,
    pub severity: LintSeverity,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub table: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub column: Option<String>,
    pub message: String,
}

impl fmt::Display for LintFinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut loc_parts = Vec::new();
        if let Some(file) = &self.file {
            loc_parts.push(file.clone());
        }
        if let Some(query) = &self.query {
            loc_parts.push(format!("query `{query}`"));
        }
        if let Some(table) = &self.table {
            if let Some(col) = &self.column {
                loc_parts.push(format!("column `{table}.{col}`"));
            } else {
                loc_parts.push(format!("table `{table}`"));
            }
        }
        if loc_parts.is_empty() {
            write!(f, "{}[{}]: {}", self.severity, self.rule, self.message)
        } else {
            write!(
                f,
                "{}[{}] ({}): {}",
                self.severity,
                self.rule,
                loc_parts.join(" "),
                self.message
            )
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LintSummary {
    pub total: usize,
    pub errors: usize,
    pub warnings: usize,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LintReport {
    pub summary: LintSummary,
    pub findings: Vec<LintFinding>,
}

impl LintReport {
    pub fn has_errors(&self) -> bool {
        self.summary.errors > 0
    }

    pub fn has_findings(&self) -> bool {
        self.summary.total > 0
    }

    /// Format a deterministic, human-readable lint report.
    pub fn format_human(&self) -> String {
        if self.findings.is_empty() {
            return "No lint issues found.\n".to_string();
        }
        let mut out = String::new();
        for finding in &self.findings {
            out.push_str(&format!("{finding}\n"));
        }
        out.push_str(&format!(
            "\nSummary: {} error(s), {} warning(s) ({} total)\n",
            self.summary.errors, self.summary.warnings, self.summary.total
        ));
        out
    }
}

// -- Static regex patterns ----------------------------------------------------

static PARAM_ANNOTATION_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"--\s*@param\s+\$(\d+)\s+(\w+)").unwrap());

static TABLE_REF_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)\b(?:FROM|JOIN|INTO|UPDATE)\s+(?:ONLY\s+)?(?:(?:[`"\[]?[A-Za-z_][A-Za-z0-9_]*[`"\]]?)\.)?([`"\[]?[A-Za-z_][A-Za-z0-9_]*[`"\]]?)"#,
    )
    .unwrap()
});

static QUALIFIED_COL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"([`"\[]?[A-Za-z_][A-Za-z0-9_]*[`"\]]?)\s*\.\s*([`"\[]?[A-Za-z_][A-Za-z0-9_]*[`"\]]?|\*)"#,
    )
    .unwrap()
});

static IDENT_TOKEN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"[`"\[]?([A-Za-z_][A-Za-z0-9_]*)[`"\]]?"#).unwrap());

static RETURNING_STAR_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)\bRETURNING\s+(?:([`"\[]?[A-Za-z_][A-Za-z0-9_]*[`"\]]?)\.)?\*"#).unwrap()
});

static DISTINCT_PREFIX_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^DISTINCT(?:\s+ON\s*\([^)]*\))?\s+").unwrap());

static AUTO_SUFFIX_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(.+)_([1-9][0-9]*)$").unwrap());

// -- Helpers ------------------------------------------------------------------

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

fn strip_sql_comments(sql: &str) -> String {
    let mut out = String::with_capacity(sql.len());
    let mut chars = sql.chars().peekable();
    let mut in_single = false;
    let mut in_double = false;
    let mut in_line = false;
    let mut in_block = false;

    while let Some(c) = chars.next() {
        if in_line {
            if c == '\n' {
                in_line = false;
                out.push('\n');
            } else {
                out.push(' ');
            }
            continue;
        }
        if in_block {
            if c == '*' && chars.peek() == Some(&'/') {
                chars.next();
                in_block = false;
                out.push_str("  ");
            } else {
                out.push(' ');
            }
            continue;
        }
        if in_single {
            out.push(c);
            if c == '\'' {
                if chars.peek() == Some(&'\'') {
                    out.push(chars.next().unwrap());
                } else {
                    in_single = false;
                }
            }
            continue;
        }
        if in_double {
            out.push(c);
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    out.push(chars.next().unwrap());
                } else {
                    in_double = false;
                }
            }
            continue;
        }
        if c == '-' && chars.peek() == Some(&'-') {
            chars.next();
            in_line = true;
            out.push_str("  ");
            continue;
        }
        if c == '/' && chars.peek() == Some(&'*') {
            chars.next();
            in_block = true;
            out.push_str("  ");
            continue;
        }
        if c == '\'' {
            in_single = true;
        } else if c == '"' {
            in_double = true;
        }
        out.push(c);
    }
    out
}

/// Split a `WITH [RECURSIVE] ...` query into `(cte_body_slices, main_statement_slice)`.
fn extract_cte_and_main_statements(sql: &str) -> (Vec<&str>, &str) {
    let trimmed = sql.trim();
    let scan = mask_sql_literals_and_quoted_idents(trimmed);
    let bytes = scan.as_bytes();
    if !keyword_at(bytes, 0, b"WITH") {
        return (Vec::new(), trimmed);
    }

    let mut pos = b"WITH".len();
    while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
        pos += 1;
    }
    if keyword_at(bytes, pos, b"RECURSIVE") {
        pos += b"RECURSIVE".len();
    }

    let mut cte_bodies = Vec::new();
    loop {
        // Advance to AS ( ... )
        let mut found_open = None;
        let mut depth = 0i32;
        while pos < bytes.len() {
            match bytes[pos] {
                b'(' if depth == 0 => {
                    // Skip optional column list `cte_name (c1, c2) AS (...)` by checking whether AS follows
                    let mut close = pos;
                    let mut d = 0i32;
                    while close < bytes.len() {
                        match bytes[close] {
                            b'(' => d += 1,
                            b')' => {
                                d -= 1;
                                if d == 0 {
                                    break;
                                }
                            }
                            _ => {}
                        }
                        close += 1;
                    }
                    let mut after = close + 1;
                    while after < bytes.len() && bytes[after].is_ascii_whitespace() {
                        after += 1;
                    }
                    if keyword_at(bytes, after, b"AS") {
                        pos = after + b"AS".len();
                        continue;
                    }
                    found_open = Some((pos, close));
                    break;
                }
                b'(' => depth += 1,
                b')' => depth = (depth - 1).max(0),
                _ => {}
            }
            pos += 1;
        }

        let Some((open_idx, close_idx)) = found_open else {
            return (cte_bodies, trimmed);
        };
        if close_idx > open_idx + 1 && close_idx < trimmed.len() {
            cte_bodies.push(trimmed[open_idx + 1..close_idx].trim());
        }
        pos = close_idx + 1;
        while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if bytes.get(pos) == Some(&b',') {
            pos += 1;
            continue;
        }
        break;
    }

    let main_stmt = if pos < trimmed.len() {
        trimmed[pos..].trim()
    } else {
        trimmed
    };
    (cte_bodies, main_stmt)
}

fn has_depth0_where(stmt: &str) -> bool {
    let scan = mask_sql_literals_and_quoted_idents(stmt);
    let bytes = scan.as_bytes();
    let mut depth = 0i32;
    for i in 0..bytes.len() {
        match bytes[i] {
            b'(' => depth += 1,
            b')' => depth = (depth - 1).max(0),
            _ if depth == 0 && keyword_at(bytes, i, b"WHERE") => return true,
            _ => {}
        }
    }
    false
}

/// Rule 1: Detect `UPDATE` or `DELETE` statements without a top-level `WHERE` clause.
fn check_missing_where(sql: &str, file: &str, query_name: &str, out: &mut Vec<LintFinding>) {
    let no_comments = strip_sql_comments(sql);
    let (cte_bodies, main_stmt) = extract_cte_and_main_statements(&no_comments);

    for stmt in cte_bodies.into_iter().chain(std::iter::once(main_stmt)) {
        let trimmed = stmt.trim();
        let scan = mask_sql_literals_and_quoted_idents(trimmed);
        let bytes = scan.as_bytes();
        let kind = if keyword_at(bytes, 0, b"UPDATE") {
            Some("UPDATE")
        } else if keyword_at(bytes, 0, b"DELETE") {
            Some("DELETE")
        } else {
            None
        };

        if let Some(dml) = kind
            && !has_depth0_where(trimmed)
        {
            out.push(LintFinding {
                rule: LintRule::MissingWhereClause,
                severity: LintSeverity::Error,
                file: Some(file.to_string()),
                query: Some(query_name.to_string()),
                table: None,
                column: None,
                message: format!(
                    "{dml} statement is missing a WHERE clause and would affect every row"
                ),
            });
        }
    }
}

fn select_list_has_bare_star(stmt: &str) -> bool {
    let Some(cols_part) = extract_select_cols_part(stmt) else {
        return false;
    };
    let trimmed = cols_part.trim();
    let without_distinct = if let Some(m) = DISTINCT_PREFIX_RE.find(trimmed) {
        trimmed[m.end()..].trim()
    } else {
        trimmed
    };
    if without_distinct == "*" {
        return true;
    }
    split_column_defs(without_distinct)
        .iter()
        .any(|item| item.trim() == "*")
}

/// Rule 2: Detect unqualified `SELECT *` across multi-table `JOIN`s (including CTEs,
/// compound branches, and subqueries).
fn check_select_star_join_stmt(
    stmt: &str,
    file: &str,
    query_name: &str,
    out: &mut Vec<LintFinding>,
) {
    let branches = split_compound_branches(stmt);
    if branches.len() > 1 {
        for b in branches {
            check_select_star_join_stmt(&stmt[b.start..b.end], file, query_name, out);
        }
        return;
    }

    if has_outer_join(stmt) && select_list_has_bare_star(stmt) {
        out.push(LintFinding {
            rule: LintRule::SelectStarJoin,
            severity: LintSeverity::Error,
            file: Some(file.to_string()),
            query: Some(query_name.to_string()),
            table: None,
            column: None,
            message:
                "avoid `SELECT *` across multi-table JOINs; list explicit qualified columns instead"
                    .to_string(),
        });
    }

    let masked = mask_sql_string_literals(stmt);
    for (sub_start, sub_end) in extract_subquery_spans(&masked) {
        let sub = &stmt[sub_start..sub_end];
        if sub.len() < stmt.len() {
            check_select_star_join_stmt(sub, file, query_name, out);
        }
    }
}

fn check_select_star_join(sql: &str, file: &str, query_name: &str, out: &mut Vec<LintFinding>) {
    let no_comments = strip_sql_comments(sql);
    let (cte_bodies, main_stmt) = extract_cte_and_main_statements(&no_comments);
    for stmt in cte_bodies.into_iter().chain(std::iter::once(main_stmt)) {
        check_select_star_join_stmt(stmt, file, query_name, out);
    }
}

/// Rule 3a: Detect duplicate `-- @param` override names in raw query comments.
fn check_duplicate_param_annotations(
    comments: &str,
    file: &str,
    query_name: &str,
    out: &mut Vec<LintFinding>,
) -> HashSet<String> {
    let mut indices_by_name: BTreeMap<String, Vec<u32>> = BTreeMap::new();
    let mut explicit_names = HashSet::new();

    for line in comments.lines() {
        if let Some(cap) = PARAM_ANNOTATION_RE.captures(line.trim())
            && let Ok(idx) = cap[1].parse::<u32>()
            && idx > 0
        {
            let name = cap[2].to_string();
            let key = name.to_lowercase();
            explicit_names.insert(key.clone());
            let entry = indices_by_name.entry(key).or_default();
            if !entry.contains(&idx) {
                entry.push(idx);
            }
        }
    }

    for (name, mut idxs) in indices_by_name {
        if idxs.len() > 1 {
            idxs.sort();
            let idx_list: Vec<String> = idxs.iter().map(|i| format!("${i}")).collect();
            out.push(LintFinding {
                rule: LintRule::DuplicateParamName,
                severity: LintSeverity::Warning,
                file: Some(file.to_string()),
                query: Some(query_name.to_string()),
                table: None,
                column: None,
                message: format!(
                    "duplicate @param name `{name}` assigned to {}",
                    idx_list.join(", ")
                ),
            });
        }
    }

    explicit_names
}

/// Rule 3b: Detect duplicate parameter names on a parsed `QueryDef` (both exact duplicates
/// and auto-disambiguated `col_1` / `col_2` collisions lacking `-- @param` overrides).
fn check_duplicate_query_params(
    query: &QueryDef,
    explicit_override_names: &HashSet<String>,
    out: &mut Vec<LintFinding>,
) {
    let mut by_exact: BTreeMap<String, Vec<u32>> = BTreeMap::new();
    for p in &query.params {
        by_exact
            .entry(p.name.to_lowercase())
            .or_default()
            .push(p.index);
    }

    for (name, idxs) in &by_exact {
        if idxs.len() > 1 {
            let idx_list: Vec<String> = idxs.iter().map(|i| format!("${i}")).collect();
            out.push(LintFinding {
                rule: LintRule::DuplicateParamName,
                severity: LintSeverity::Warning,
                file: Some(query.source_file.clone()),
                query: Some(query.name.clone()),
                table: None,
                column: None,
                message: format!(
                    "duplicate parameter name `{name}` on parameters {}",
                    idx_list.join(", ")
                ),
            });
        }
    }

    // Detect auto-disambiguated `<base>_1`, `<base>_2` pairs produced when a query binds
    // the same column multiple times without explicit `-- @param` annotations.
    let mut suffixed_groups: BTreeMap<String, Vec<(u32, String)>> = BTreeMap::new();
    for p in &query.params {
        let lower = p.name.to_lowercase();
        if explicit_override_names.contains(&lower) {
            continue;
        }
        if let Some(cap) = AUTO_SUFFIX_RE.captures(&lower) {
            let base = cap[1].to_string();
            if base == "param" {
                continue;
            }
            if let Ok(num) = cap[2].parse::<u32>() {
                suffixed_groups
                    .entry(base)
                    .or_default()
                    .push((num, p.name.clone()));
            }
        }
    }

    for (base, mut entries) in suffixed_groups {
        entries.sort_by_key(|(n, _)| *n);
        let has_seq_pair = entries.len() >= 2
            && entries[0].0 == 1
            && entries[1].0 == 2
            && !explicit_override_names.contains(&base);
        if has_seq_pair {
            let names: Vec<String> = entries.iter().map(|(_, n)| format!("`{n}`")).collect();
            out.push(LintFinding {
                rule: LintRule::DuplicateParamName,
                severity: LintSeverity::Warning,
                file: Some(query.source_file.clone()),
                query: Some(query.name.clone()),
                table: None,
                column: None,
                message: format!(
                    "duplicate inferred parameter name `{base}` (auto-renamed to {}); add explicit `-- @param` annotations",
                    names.join(", ")
                ),
            });
        }
    }
}

fn mark_all_table_cols(
    tname: &str,
    table_map: &HashMap<String, &TableDef>,
    used_columns: &mut HashMap<String, HashSet<String>>,
) {
    if let Some(tbl) = table_map.get(tname) {
        let entry = used_columns.entry(tname.to_string()).or_default();
        for c in &tbl.columns {
            entry.insert(c.name.to_lowercase());
        }
    }
}

/// Collect referenced tables and columns from a single SQL query string (and optional parsed QueryDef).
fn collect_schema_usage_for_sql(
    sql: &str,
    parsed_query: Option<&QueryDef>,
    tables: &[TableDef],
    table_map: &HashMap<String, &TableDef>,
    used_tables: &mut HashSet<String>,
    used_columns: &mut HashMap<String, HashSet<String>>,
) {
    let no_comments = strip_sql_comments(sql);
    let masked = mask_sql_string_literals(&no_comments);

    // 1. Collect all referenced schema tables in this query
    let mut query_tables: Vec<String> = Vec::new();
    for cap in TABLE_REF_RE.captures_iter(&masked) {
        let name = strip_ident_quotes(&cap[1]).to_lowercase();
        if table_map.contains_key(&name) {
            used_tables.insert(name.clone());
            if !query_tables.contains(&name) {
                query_tables.push(name);
            }
        }
    }

    // 2. Build alias map from JOIN/FROM clauses + INSERT alias + EXCLUDED
    let mut alias_to_table: HashMap<String, String> = HashMap::new();
    for tname in &query_tables {
        alias_to_table.insert(tname.clone(), tname.clone());
    }

    let (cte_bodies, main_stmt) = extract_cte_and_main_statements(&no_comments);
    let mut all_scopes: Vec<&str> = Vec::new();
    for body in cte_bodies {
        all_scopes.push(body);
    }
    all_scopes.push(main_stmt);

    // Also include subquery scopes
    let mut extra_subqueries: Vec<String> = Vec::new();
    for scope in &all_scopes {
        let m = mask_sql_string_literals(scope);
        for (s, e) in extract_subquery_spans(&m) {
            extra_subqueries.push(scope[s..e].to_string());
        }
    }

    let mut register_scope_aliases = |scope: &str| {
        if let Ok(amap) = parse_join_clauses(scope, tables, "") {
            for (qual, entry) in amap.qualifiers_and_entries() {
                alias_to_table.insert(qual.to_lowercase(), entry.table.name.to_lowercase());
            }
        }
        let m = mask_sql_string_literals(scope);
        if let Some(alias) = crate::parser::upsert::extract_insert_target_alias(&m)
            && let Some(first_tbl) = query_tables.first()
        {
            alias_to_table.insert(alias, first_tbl.clone());
        }
        if crate::parser::upsert::parse_upsert(&m).is_some()
            && let Some(first_tbl) = query_tables.first()
        {
            alias_to_table.insert("excluded".to_string(), first_tbl.clone());
        }
    };

    for scope in &all_scopes {
        register_scope_aliases(scope);
    }
    for sub in &extra_subqueries {
        register_scope_aliases(sub);
    }

    // 3. Check `SELECT *`, `SELECT tbl.*`, and `RETURNING *` / `RETURNING tbl.*`
    for scope in all_scopes
        .iter()
        .copied()
        .chain(extra_subqueries.iter().map(String::as_str))
    {
        let branches = split_compound_branches(scope);
        let branch_slices: Vec<&str> = if branches.len() > 1 {
            branches.iter().map(|b| &scope[b.start..b.end]).collect()
        } else {
            vec![scope]
        };

        for br in branch_slices {
            if let Some(cols_part) = extract_select_cols_part(br) {
                let trimmed = cols_part.trim();
                let without_distinct = if let Some(m) = DISTINCT_PREFIX_RE.find(trimmed) {
                    trimmed[m.end()..].trim()
                } else {
                    trimmed
                };
                for item in split_column_defs(without_distinct) {
                    let it = item.trim();
                    if it == "*" {
                        // Single-table SELECT * marks all columns of its FROM table(s)
                        let br_masked = mask_sql_string_literals(br);
                        if let Some(from_body) = extract_outer_from_body(&br_masked) {
                            for cap in TABLE_REF_RE.captures_iter(&format!("FROM {from_body}")) {
                                let tname = strip_ident_quotes(&cap[1]).to_lowercase();
                                if table_map.contains_key(&tname) {
                                    mark_all_table_cols(&tname, table_map, used_columns);
                                }
                            }
                        } else if query_tables.len() == 1 {
                            mark_all_table_cols(&query_tables[0], table_map, used_columns);
                        }
                    } else if let Some(prefix) = it.strip_suffix(".*") {
                        let qual = strip_ident_quotes(prefix).to_lowercase();
                        if let Some(tname) = alias_to_table.get(&qual).cloned() {
                            mark_all_table_cols(&tname, table_map, used_columns);
                        }
                    }
                }
            }
        }
    }

    for cap in RETURNING_STAR_RE.captures_iter(&masked) {
        if let Some(qual_m) = cap.get(1) {
            let qual = strip_ident_quotes(qual_m.as_str()).to_lowercase();
            if let Some(tname) = alias_to_table.get(&qual).cloned() {
                mark_all_table_cols(&tname, table_map, used_columns);
            }
        } else if let Some(first_tbl) = query_tables.first().cloned() {
            mark_all_table_cols(&first_tbl, table_map, used_columns);
        }
    }

    // 4. Mark columns from parsed QueryDef.returns
    if let Some(q) = parsed_query {
        for col in &q.returns {
            if let Some(src) = &col.source_table {
                let tname = src.to_lowercase();
                if table_map.contains_key(&tname) {
                    used_tables.insert(tname.clone());
                    used_columns
                        .entry(tname)
                        .or_default()
                        .insert(col.name.to_lowercase());
                }
            } else if query_tables.len() == 1 {
                let tname = &query_tables[0];
                if let Some(tbl) = table_map.get(tname)
                    && tbl
                        .columns
                        .iter()
                        .any(|c| c.name.eq_ignore_ascii_case(&col.name))
                {
                    used_columns
                        .entry(tname.clone())
                        .or_default()
                        .insert(col.name.to_lowercase());
                }
            }
        }
    }

    // 5. Mark qualified column references (`alias.col` / `table.col`)
    for cap in QUALIFIED_COL_RE.captures_iter(&masked) {
        let qual = strip_ident_quotes(&cap[1]).to_lowercase();
        let col_raw = cap[2].trim();
        if let Some(tname) = alias_to_table.get(&qual).cloned() {
            if col_raw == "*" {
                mark_all_table_cols(&tname, table_map, used_columns);
            } else {
                let col_name = strip_ident_quotes(col_raw).to_lowercase();
                if let Some(tbl) = table_map.get(&tname)
                    && tbl
                        .columns
                        .iter()
                        .any(|c| c.name.eq_ignore_ascii_case(&col_name))
                {
                    used_columns.entry(tname).or_default().insert(col_name);
                }
            }
        }
    }

    // 6. Mark unqualified column identifiers against the query's referenced tables
    // Strip qualified tokens first so `other_alias.id` does not mark `users.id` as used.
    let without_qualified = QUALIFIED_COL_RE.replace_all(&masked, " ");
    let mut candidate_idents: HashSet<String> = HashSet::new();
    for cap in IDENT_TOKEN_RE.captures_iter(&without_qualified) {
        candidate_idents.insert(cap[1].to_lowercase());
    }

    for tname in &query_tables {
        if let Some(tbl) = table_map.get(tname) {
            let entry = used_columns.entry(tname.clone()).or_default();
            for col in &tbl.columns {
                let col_lower = col.name.to_lowercase();
                if candidate_idents.contains(&col_lower) {
                    entry.insert(col_lower);
                }
            }
        }
    }
}

/// Rule 4: Emit `unused_table` and `unused_column` findings deterministically.
fn emit_unused_schema_findings(
    tables: &[TableDef],
    used_tables: &HashSet<String>,
    used_columns: &HashMap<String, HashSet<String>>,
    out: &mut Vec<LintFinding>,
) {
    let mut sorted_tables: Vec<&TableDef> = tables.iter().collect();
    sorted_tables.sort_by_key(|a| a.name.to_lowercase());

    for tbl in sorted_tables {
        let tname = tbl.name.to_lowercase();
        if !used_tables.contains(&tname) {
            out.push(LintFinding {
                rule: LintRule::UnusedTable,
                severity: LintSeverity::Warning,
                file: None,
                query: None,
                table: Some(tbl.name.clone()),
                column: None,
                message: format!("table `{}` is never referenced by any query", tbl.name),
            });
            continue;
        }

        let used_cols = used_columns.get(&tname);
        let mut sorted_cols: Vec<&str> = tbl.columns.iter().map(|c| c.name.as_str()).collect();
        sorted_cols.sort_by_key(|c| c.to_lowercase());

        for col_name in sorted_cols {
            let is_used = used_cols.is_some_and(|set| set.contains(&col_name.to_lowercase()));
            if !is_used {
                out.push(LintFinding {
                    rule: LintRule::UnusedColumn,
                    severity: LintSeverity::Warning,
                    file: None,
                    query: None,
                    table: Some(tbl.name.clone()),
                    column: Some(col_name.to_string()),
                    message: format!(
                        "column `{}.{}` is never referenced by any query",
                        tbl.name, col_name
                    ),
                });
            }
        }
    }
}

fn finalize_report(mut findings: Vec<LintFinding>) -> LintReport {
    findings.sort_by(|a, b| {
        a.severity
            .cmp(&b.severity)
            .then_with(|| a.rule.cmp(&b.rule))
            .then_with(|| a.file.cmp(&b.file))
            .then_with(|| a.query.cmp(&b.query))
            .then_with(|| a.table.cmp(&b.table))
            .then_with(|| a.column.cmp(&b.column))
            .then_with(|| a.message.cmp(&b.message))
    });

    let mut deduped = Vec::with_capacity(findings.len());
    for f in findings {
        if deduped.last() != Some(&f) {
            deduped.push(f);
        }
    }

    let errors = deduped
        .iter()
        .filter(|f| f.severity == LintSeverity::Error)
        .count();
    let warnings = deduped
        .iter()
        .filter(|f| f.severity == LintSeverity::Warning)
        .count();

    LintReport {
        summary: LintSummary {
            total: deduped.len(),
            errors,
            warnings,
        },
        findings: deduped,
    }
}

// -- Public API ---------------------------------------------------------------

/// Lint a parsed [`SqlcxIR`] completely offline.
pub fn lint_ir(ir: &SqlcxIR) -> LintReport {
    let mut findings = Vec::new();
    let table_map: HashMap<String, &TableDef> = ir
        .tables
        .iter()
        .map(|t| (t.name.to_lowercase(), t))
        .collect();
    let mut used_tables = HashSet::new();
    let mut used_columns = HashMap::new();
    let empty_overrides = HashSet::new();

    for query in &ir.queries {
        check_missing_where(&query.sql, &query.source_file, &query.name, &mut findings);
        check_select_star_join(&query.sql, &query.source_file, &query.name, &mut findings);
        check_duplicate_query_params(query, &empty_overrides, &mut findings);
        collect_schema_usage_for_sql(
            &query.sql,
            Some(query),
            &ir.tables,
            &table_map,
            &mut used_tables,
            &mut used_columns,
        );
    }

    emit_unused_schema_findings(&ir.tables, &used_tables, &used_columns, &mut findings);
    finalize_report(findings)
}

/// Parse and lint raw schema SQL and query files (`(source_file, sql_content)`) offline.
///
/// Unlike codegen parsing, this continues past query blocks that violate lint rules such
/// as `SELECT *` across JOINs so every finding is surfaced in one deterministic report.
pub fn lint_sql(
    parser_name: &str,
    schema_sql: &str,
    query_files: &[(String, String)],
) -> Result<LintReport> {
    let parser = resolve_parser(parser_name)?;
    let (tables, enums) = if schema_sql.trim().is_empty() {
        (Vec::new(), Vec::new())
    } else {
        parser.parse_schema(schema_sql)?
    };

    let table_map: HashMap<String, &TableDef> =
        tables.iter().map(|t| (t.name.to_lowercase(), t)).collect();
    let mut used_tables = HashSet::new();
    let mut used_columns = HashMap::new();
    let mut findings = Vec::new();

    for (source_file, content) in query_files {
        let blocks = split_query_blocks(content);
        for block in blocks {
            check_missing_where(&block.sql, source_file, &block.name, &mut findings);
            check_select_star_join(&block.sql, source_file, &block.name, &mut findings);
            let explicit_overrides = check_duplicate_param_annotations(
                &block.comments,
                source_file,
                &block.name,
                &mut findings,
            );

            // Reconstruct the single query block so we can infer params/returns cleanly
            // without failing the entire lint run if one query triggers a parser error.
            let single_block_sql = format!("{}{}\n", block.comments, block.sql);
            let parsed_query = parser
                .parse_queries(&single_block_sql, &tables, &enums, source_file)
                .ok()
                .and_then(|mut qs| qs.pop());

            if let Some(ref q) = parsed_query {
                check_duplicate_query_params(q, &explicit_overrides, &mut findings);
            }

            collect_schema_usage_for_sql(
                &block.sql,
                parsed_query.as_ref(),
                &tables,
                &table_map,
                &mut used_tables,
                &mut used_columns,
            );
        }
    }

    emit_unused_schema_findings(&tables, &used_tables, &used_columns, &mut findings);
    Ok(finalize_report(findings))
}

// -- Tests --------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_SCHEMA: &str = r#"
CREATE TABLE users (
  id SERIAL PRIMARY KEY,
  name TEXT NOT NULL,
  email TEXT NOT NULL UNIQUE,
  bio TEXT,
  created_at TIMESTAMP NOT NULL DEFAULT NOW()
);

CREATE TABLE posts (
  id SERIAL PRIMARY KEY,
  user_id INTEGER NOT NULL REFERENCES users(id),
  title TEXT NOT NULL,
  body TEXT NOT NULL
);

CREATE TABLE audit_logs (
  id SERIAL PRIMARY KEY,
  action TEXT NOT NULL
);
"#;

    #[test]
    fn detects_missing_where_on_update_and_delete_but_allows_scoped_and_upserts() {
        let queries = r#"
-- name: WipeUsers :exec
DELETE FROM users;

-- name: ResetAllBios :exec
UPDATE users SET bio = NULL;

-- name: DeleteUser :exec
DELETE FROM users WHERE id = $1;

-- name: UpdateUserName :exec
UPDATE users SET name = $1 WHERE id = $2;

-- name: UpsertUser :exec
INSERT INTO users (name, email) VALUES ($1, $2)
ON CONFLICT (email) DO UPDATE SET name = EXCLUDED.name;

-- name: UpdateWithSubqueryNoOuterWhere :exec
UPDATE users SET bio = (SELECT title FROM posts WHERE id = 1);
"#;
        let report = lint_sql(
            "postgres",
            SAMPLE_SCHEMA,
            &[("queries/users.sql".to_string(), queries.to_string())],
        )
        .unwrap();

        let missing_where: Vec<&LintFinding> = report
            .findings
            .iter()
            .filter(|f| f.rule == LintRule::MissingWhereClause)
            .collect();
        assert_eq!(missing_where.len(), 3, "{missing_where:?}");
        let names: Vec<&str> = missing_where
            .iter()
            .filter_map(|f| f.query.as_deref())
            .collect();
        assert!(names.contains(&"WipeUsers"));
        assert!(names.contains(&"ResetAllBios"));
        assert!(names.contains(&"UpdateWithSubqueryNoOuterWhere"));
        assert!(!names.contains(&"DeleteUser"));
        assert!(!names.contains(&"UpdateUserName"));
        assert!(!names.contains(&"UpsertUser"));
        assert!(report.has_errors());
    }

    #[test]
    fn detects_select_star_across_joins_but_allows_single_table_and_count_star() {
        let queries = r#"
-- name: BadJoinStar :many
SELECT * FROM users u INNER JOIN posts p ON u.id = p.user_id;

-- name: GoodSingleTableStar :many
SELECT * FROM users WHERE id = $1;

-- name: GoodJoinExplicit :many
SELECT u.id, p.title, COUNT(*) AS post_count
FROM users u
INNER JOIN posts p ON u.id = p.user_id
GROUP BY u.id, p.title;
"#;
        let report = lint_sql(
            "postgres",
            SAMPLE_SCHEMA,
            &[("queries/users.sql".to_string(), queries.to_string())],
        )
        .unwrap();

        let star_joins: Vec<&LintFinding> = report
            .findings
            .iter()
            .filter(|f| f.rule == LintRule::SelectStarJoin)
            .collect();
        assert_eq!(star_joins.len(), 1, "{star_joins:?}");
        assert_eq!(star_joins[0].query.as_deref(), Some("BadJoinStar"));
        assert_eq!(star_joins[0].severity, LintSeverity::Error);
    }

    #[test]
    fn detects_duplicate_param_names_from_overrides_and_repeated_columns() {
        let queries = r#"
-- name: DuplicateOverride :many
-- @param $1 user_key
-- @param $2 user_key
SELECT id, name FROM users WHERE id = $1 OR email = $2;

-- name: DuplicateInferred :many
SELECT id, name FROM users WHERE created_at > $1 AND created_at < $2;

-- name: CleanNamedRange :many
-- @param $1 start_at
-- @param $2 end_at
SELECT id, name FROM users WHERE created_at > $1 AND created_at < $2;
"#;
        let report = lint_sql(
            "postgres",
            SAMPLE_SCHEMA,
            &[("queries/users.sql".to_string(), queries.to_string())],
        )
        .unwrap();

        let dup_params: Vec<&LintFinding> = report
            .findings
            .iter()
            .filter(|f| f.rule == LintRule::DuplicateParamName)
            .collect();
        assert_eq!(dup_params.len(), 2, "{dup_params:?}");
        let names: Vec<&str> = dup_params
            .iter()
            .filter_map(|f| f.query.as_deref())
            .collect();
        assert!(names.contains(&"DuplicateOverride"));
        assert!(names.contains(&"DuplicateInferred"));
        assert!(!names.contains(&"CleanNamedRange"));
    }

    #[test]
    fn detects_unused_tables_and_unused_columns_deterministically() {
        let queries = r#"
-- name: GetUserEmail :one
SELECT id, email FROM users WHERE id = $1;

-- name: ListPostTitles :many
SELECT p.id, p.title FROM posts p WHERE p.user_id = $1;
"#;
        let report = lint_sql(
            "postgres",
            SAMPLE_SCHEMA,
            &[("queries/app.sql".to_string(), queries.to_string())],
        )
        .unwrap();

        let unused_tables: Vec<&str> = report
            .findings
            .iter()
            .filter(|f| f.rule == LintRule::UnusedTable)
            .filter_map(|f| f.table.as_deref())
            .collect();
        assert_eq!(unused_tables, vec!["audit_logs"]);

        let unused_cols: Vec<(&str, &str)> = report
            .findings
            .iter()
            .filter(|f| f.rule == LintRule::UnusedColumn)
            .map(|f| {
                (
                    f.table.as_deref().unwrap_or(""),
                    f.column.as_deref().unwrap_or(""),
                )
            })
            .collect();
        // audit_logs is already reported as unused_table, so its columns are not repeated.
        assert_eq!(
            unused_cols,
            vec![
                ("posts", "body"),
                ("users", "bio"),
                ("users", "created_at"),
                ("users", "name"),
            ]
        );
    }

    #[test]
    fn clean_schema_and_queries_produce_zero_findings() {
        let schema = r#"
CREATE TABLE users (
  id SERIAL PRIMARY KEY,
  name TEXT NOT NULL,
  email TEXT NOT NULL UNIQUE
);
"#;
        let queries = r#"
-- name: GetUser :one
SELECT id, name, email FROM users WHERE id = $1;

-- name: UpdateUserName :exec
UPDATE users SET name = $1 WHERE id = $2;
"#;
        let report = lint_sql(
            "postgres",
            schema,
            &[("queries/users.sql".to_string(), queries.to_string())],
        )
        .unwrap();
        assert!(!report.has_findings(), "unexpected: {:?}", report.findings);
        assert_eq!(report.format_human(), "No lint issues found.\n");
    }

    #[test]
    fn lint_ir_detects_exact_duplicate_param_names() {
        use crate::ir::{ColumnDef, ParamDef, QueryCommand, SqlType, SqlTypeCategory};

        let text_ty = SqlType {
            raw: "text".to_string(),
            normalized: "text".to_string(),
            category: SqlTypeCategory::String,
            element_type: None,
            enum_name: None,
            enum_values: None,
            json_shape: None,
        };
        let ir = SqlcxIR {
            tables: vec![TableDef {
                name: "users".to_string(),
                columns: vec![ColumnDef {
                    name: "name".to_string(),
                    alias: None,
                    source_table: None,
                    sql_type: text_ty.clone(),
                    nullable: false,
                    has_default: false,
                }],
                primary_key: vec![],
                unique_constraints: vec![],
                kind: crate::ir::RelationKind::Table,
            }],
            queries: vec![QueryDef {
                name: "FindUsers".to_string(),
                command: QueryCommand::Many,
                sql: "SELECT name FROM users WHERE name = $1 OR name = $2".to_string(),
                params: vec![
                    ParamDef {
                        index: 1,
                        name: "name".to_string(),
                        sql_type: text_ty.clone(),
                        is_slice: false,
                        nullable: false,
                    },
                    ParamDef {
                        index: 2,
                        name: "name".to_string(),
                        sql_type: text_ty,
                        is_slice: false,
                        nullable: false,
                    },
                ],
                param_occurrences: vec![],
                returns: vec![],
                source_file: "queries/users.sql".to_string(),
            }],
            enums: vec![],
        };

        let report = lint_ir(&ir);
        assert_eq!(report.summary.warnings, 1);
        assert_eq!(report.findings[0].rule, LintRule::DuplicateParamName);
    }
}
