//! Single-table and multi-table FROM/JOIN resolution and nullability inference.
//!
//! Supported JOIN forms across Postgres, MySQL, and SQLite:
//! - `INNER JOIN` / `JOIN`
//! - `LEFT [OUTER] JOIN` (right-hand table columns become nullable)
//! - `RIGHT [OUTER] JOIN` (previously joined left-hand table columns become nullable)
//! - `FULL [OUTER] JOIN` (both previously joined and right-hand table columns become nullable)
//!
//! Also supports single-table qualified column selects (e.g. `u.id`, `users.email`,
//! `u.email AS user_email`, `u.*`) with optional table aliases and quoted identifiers.
//!
//! Unsupported join forms (`CROSS JOIN`, `NATURAL [...] JOIN`, `USING (...)`,
//! bare `OUTER JOIN`, and `SELECT *` across multi-table joins) return clear parse errors.

use std::collections::HashMap;
use std::sync::LazyLock;

use regex::Regex;

use crate::error::{Result, SqlcxError};
use crate::ir::{ColumnDef, EnumDef, TableDef};
use crate::parser::expr::{ExprContext, SqlDialect, infer_select_expression};
use crate::parser::{
    make_unknown_column, mask_sql_literals_and_quoted_idents, mask_sql_string_literals,
    split_column_defs, strip_ident_quotes,
};

/// A table reference registered in an [`AliasMap`], along with whether
/// outer-join semantics can produce NULL values for all columns from this reference.
#[derive(Debug, Clone, Copy)]
pub struct AliasEntry<'a> {
    pub table: &'a TableDef,
    pub nullable: bool,
}

/// Maps alias (or bare table name) to the underlying `TableDef` and its
/// join-induced nullability.
#[derive(Debug)]
pub struct AliasMap<'a> {
    entries: HashMap<String, AliasEntry<'a>>,
}

impl<'a> AliasMap<'a> {
    pub fn new() -> Self {
        Self {
            entries: HashMap::new(),
        }
    }

    pub fn insert(&mut self, qualifier: &str, table: &'a TableDef) {
        self.insert_with_nullability(qualifier, table, false);
    }

    pub fn insert_with_nullability(
        &mut self,
        qualifier: &str,
        table: &'a TableDef,
        nullable: bool,
    ) {
        self.entries
            .insert(qualifier.to_lowercase(), AliasEntry { table, nullable });
    }

    pub fn insert_if_absent(&mut self, qualifier: &str, table: &'a TableDef, nullable: bool) {
        self.entries
            .entry(qualifier.to_lowercase())
            .or_insert(AliasEntry { table, nullable });
    }

    pub fn mark_all_nullable(&mut self) {
        for entry in self.entries.values_mut() {
            entry.nullable = true;
        }
    }

    pub fn lookup(&self, qualifier: &str) -> Option<&'a TableDef> {
        self.entries.get(&qualifier.to_lowercase()).map(|e| e.table)
    }

    pub fn lookup_entry(&self, qualifier: &str) -> Option<AliasEntry<'a>> {
        self.entries.get(&qualifier.to_lowercase()).copied()
    }

    pub fn is_nullable(&self, qualifier: &str) -> bool {
        self.lookup_entry(qualifier).is_some_and(|e| e.nullable)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn entries(&self) -> impl Iterator<Item = AliasEntry<'a>> + '_ {
        self.entries.values().copied()
    }

    pub fn qualifiers_and_entries(&self) -> impl Iterator<Item = (&str, AliasEntry<'a>)> + '_ {
        self.entries.iter().map(|(k, v)| (k.as_str(), *v))
    }
}

impl<'a> Default for AliasMap<'a> {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JoinKind {
    Inner,
    Left,
    Right,
    Full,
}

// Match `[schema.]table [AS] [alias]` with optional quoting (`"`, `` ` ``, `[...]`).
static TABLE_REF_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?is)^\s*(?:(?:[`"\[]?[A-Za-z_][A-Za-z0-9_]*[`"\]]?)\.)?([`"\[]?[A-Za-z_][A-Za-z0-9_]*[`"\]]?)(?:\s+(?:AS\s+)?([`"\[]?[A-Za-z_][A-Za-z0-9_]*[`"\]]?))?\s*$"#,
    )
    .unwrap()
});

// Match unsupported join flavors: NATURAL [...] JOIN, CROSS JOIN, USING (...).
static UNSUPPORTED_JOIN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\bNATURAL\s+(?:(?:LEFT|RIGHT|FULL|INNER)\s+)?(?:OUTER\s+)?JOIN\b|\bCROSS\s+JOIN\b|\bUSING\s*\(",
    )
    .unwrap()
});

// Match bare `OUTER JOIN` (validated separately so `LEFT/RIGHT/FULL OUTER JOIN` is allowed).
static OUTER_JOIN_KW_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bOUTER\s+JOIN\b").unwrap());

// Match supported JOIN keywords. Captures group 1 = optional LEFT|RIGHT|FULL.
static SUPPORTED_JOIN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:(LEFT|RIGHT|FULL)\s+(?:OUTER\s+)?|INNER\s+)?JOIN\b").unwrap()
});

// Case-insensitive ` ON ` separator.
static ON_SEP_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\s+ON\s+").unwrap());

// Leading `SELECT [DISTINCT | ALL]` matcher.
static SELECT_HEAD_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^\s*SELECT\s+(?:(?:DISTINCT|ALL)\s+)?").unwrap());

// Cheap predicate for JOIN keyword detection inside the outer FROM body.
static JOIN_DETECT_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\bJOIN\b").unwrap());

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

fn paren_depths(s: &str) -> Vec<i32> {
    let mut depths = vec![0i32; s.len()];
    let mut depth = 0i32;
    for (idx, b) in s.bytes().enumerate() {
        depths[idx] = depth;
        match b {
            b'(' => depth += 1,
            b')' => depth = (depth - 1).max(0),
            _ => {}
        }
    }
    depths
}

const FROM_TERMINATORS: &[&[u8]] = &[
    b"WHERE",
    b"GROUP",
    b"ORDER",
    b"HAVING",
    b"LIMIT",
    b"OFFSET",
    b"FETCH",
    b"FOR",
    b"UNION",
    b"INTERSECT",
    b"EXCEPT",
    b"RETURNING",
    b"WINDOW",
];

/// Find the byte span `(start, end)` of the outer `FROM` body at parenthesis depth 0
/// on a string-masked SQL statement (ignoring quoted identifiers like `"from"`).
fn find_outer_from_span(masked_sql: &str) -> Option<(usize, usize)> {
    let scan_sql = mask_sql_literals_and_quoted_idents(masked_sql);
    let bytes = scan_sql.as_bytes();
    let mut depth = 0i32;
    let mut from_body_start = None;

    for i in 0..bytes.len() {
        match bytes[i] {
            b'(' => depth += 1,
            b')' => depth = (depth - 1).max(0),
            _ if depth == 0 && keyword_at(bytes, i, b"FROM") => {
                from_body_start = Some(i + 4);
                break;
            }
            _ => {}
        }
    }

    let start = from_body_start?;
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
            _ if depth == 0 && FROM_TERMINATORS.iter().any(|kw| keyword_at(bytes, i, kw)) => {
                end = i;
                break;
            }
            _ => {}
        }
    }

    Some((start, end))
}

/// Extract the outer `FROM` clause body (including any JOINs) at parenthesis depth 0.
pub(crate) fn extract_outer_from_body(masked_sql: &str) -> Option<&str> {
    let (start, end) = find_outer_from_span(masked_sql)?;
    Some(masked_sql[start..end].trim())
}

/// Extract the select projection list between `SELECT [DISTINCT|ALL]` and the
/// outer `FROM` keyword (or statement end when no outer `FROM` exists, e.g. `SELECT EXISTS (...)`)
/// at parenthesis depth 0.
pub(crate) fn extract_select_cols_part(sql: &str) -> Option<&str> {
    let head = SELECT_HEAD_RE.find(sql)?;
    let masked = mask_sql_literals_and_quoted_idents(sql);
    let bytes = masked.as_bytes();
    let mut depth = 0i32;

    for i in head.end()..bytes.len() {
        match bytes[i] {
            b'(' => depth += 1,
            b')' => depth = (depth - 1).max(0),
            b';' if depth == 0 => {
                let slice = sql[head.end()..i].trim();
                return (!slice.is_empty()).then_some(slice);
            }
            _ if depth == 0
                && (keyword_at(bytes, i, b"FROM")
                    || keyword_at(bytes, i, b"WHERE")
                    || keyword_at(bytes, i, b"UNION")
                    || keyword_at(bytes, i, b"INTERSECT")
                    || keyword_at(bytes, i, b"EXCEPT")
                    || keyword_at(bytes, i, b"ORDER")
                    || keyword_at(bytes, i, b"LIMIT")) =>
            {
                let slice = sql[head.end()..i].trim();
                return (!slice.is_empty()).then_some(slice);
            }
            _ => {}
        }
    }

    let slice = sql[head.end()..].trim();
    (!slice.is_empty()).then_some(slice)
}

/// Returns true if the query's outer FROM clause contains a JOIN at parenthesis depth 0.
/// Subquery JOINs inside WHERE/SELECT do not trigger this predicate.
pub fn has_outer_join(sql: &str) -> bool {
    let masked = mask_sql_string_literals(sql);
    let Some(from_body) = extract_outer_from_body(&masked) else {
        return false;
    };
    let depths = paren_depths(from_body);
    JOIN_DETECT_RE
        .find_iter(from_body)
        .any(|m| depths.get(m.start()).copied().unwrap_or(0) == 0)
}

/// Check if `OUTER JOIN` at byte offset `start` is NOT preceded by `LEFT`, `RIGHT`, or `FULL`.
fn is_bare_outer_join(from_body: &str, start: usize) -> bool {
    let prefix = from_body[..start].trim_end();
    let last_word = prefix
        .rsplit(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .next()
        .unwrap_or("");
    !last_word.eq_ignore_ascii_case("LEFT")
        && !last_word.eq_ignore_ascii_case("RIGHT")
        && !last_word.eq_ignore_ascii_case("FULL")
}

/// Walk a query's outer FROM clause and return the alias -> (table, nullable) mapping.
/// Returns an empty map when the query has no FROM clause.
/// Supports `INNER JOIN`, `JOIN`, `LEFT [OUTER] JOIN`, `RIGHT [OUTER] JOIN`, and
/// `FULL [OUTER] JOIN`, propagating nullability left-to-right.
/// Rejects `CROSS JOIN`, `NATURAL [...] JOIN`, `USING (...)`, and bare `OUTER JOIN`.
pub fn parse_join_clauses<'a>(
    sql: &str,
    schema_tables: &'a [TableDef],
    source_file: &str,
) -> Result<AliasMap<'a>> {
    let mut map = AliasMap::new();
    let masked = mask_sql_string_literals(sql);

    let Some(from_body) = extract_outer_from_body(&masked) else {
        return Ok(map);
    };
    if from_body.is_empty() {
        return Ok(map);
    }

    let depths = paren_depths(from_body);

    for m in UNSUPPORTED_JOIN_RE.find_iter(from_body) {
        if depths.get(m.start()).copied().unwrap_or(0) == 0 {
            return Err(SqlcxError::ParseError {
                file: source_file.to_string(),
                message: format!(
                    "unsupported join flavor `{}`: supported joins are INNER JOIN, \
                     LEFT [OUTER] JOIN, RIGHT [OUTER] JOIN, and FULL [OUTER] JOIN \
                     (CROSS, NATURAL, and USING joins are not supported)",
                    m.as_str().trim()
                ),
            });
        }
    }

    for m in OUTER_JOIN_KW_RE.find_iter(from_body) {
        if depths.get(m.start()).copied().unwrap_or(0) == 0
            && is_bare_outer_join(from_body, m.start())
        {
            return Err(SqlcxError::ParseError {
                file: source_file.to_string(),
                message: format!(
                    "unsupported join flavor `{}`: specify LEFT OUTER JOIN, RIGHT OUTER JOIN, \
                     or FULL OUTER JOIN",
                    m.as_str().trim()
                ),
            });
        }
    }

    // Collect top-level (depth 0) join keyword matches.
    let join_matches: Vec<(usize, usize, JoinKind)> = SUPPORTED_JOIN_RE
        .captures_iter(from_body)
        .filter_map(|cap| {
            let m = cap.get(0)?;
            if depths.get(m.start()).copied().unwrap_or(0) != 0 {
                return None;
            }
            let kind = match cap
                .get(1)
                .map(|g| g.as_str().to_ascii_uppercase())
                .as_deref()
            {
                Some("LEFT") => JoinKind::Left,
                Some("RIGHT") => JoinKind::Right,
                Some("FULL") => JoinKind::Full,
                _ => JoinKind::Inner,
            };
            Some((m.start(), m.end(), kind))
        })
        .collect();

    if join_matches.is_empty() {
        let ref_part = split_off_on_clause(from_body);
        insert_table_ref(&mut map, ref_part, schema_tables, source_file, false)?;
        return Ok(map);
    }

    // First segment: base table before the first JOIN.
    let first_segment = &from_body[..join_matches[0].0];
    let first_ref = split_off_on_clause(first_segment);
    insert_table_ref(&mut map, first_ref, schema_tables, source_file, false)?;

    // Subsequent joined segments.
    for (idx, &(_, match_end, kind)) in join_matches.iter().enumerate() {
        let seg_end = join_matches
            .get(idx + 1)
            .map(|m| m.0)
            .unwrap_or(from_body.len());
        let segment = &from_body[match_end..seg_end];
        let ref_part = split_off_on_clause(segment);

        let right_nullable = match kind {
            JoinKind::Inner => false,
            JoinKind::Left => true,
            JoinKind::Right => {
                map.mark_all_nullable();
                false
            }
            JoinKind::Full => {
                map.mark_all_nullable();
                true
            }
        };

        insert_table_ref(
            &mut map,
            ref_part,
            schema_tables,
            source_file,
            right_nullable,
        )?;
    }

    Ok(map)
}

fn split_off_on_clause(segment: &str) -> &str {
    let depths = paren_depths(segment);
    for m in ON_SEP_RE.find_iter(segment) {
        if depths.get(m.start()).copied().unwrap_or(0) == 0 {
            return &segment[..m.start()];
        }
    }
    segment
}

fn insert_table_ref<'a>(
    map: &mut AliasMap<'a>,
    ref_part: &str,
    schema_tables: &'a [TableDef],
    source_file: &str,
    nullable: bool,
) -> Result<()> {
    let caps = TABLE_REF_RE
        .captures(ref_part)
        .ok_or_else(|| SqlcxError::ParseError {
            file: source_file.to_string(),
            message: format!("could not parse table reference `{}`", ref_part.trim()),
        })?;

    let table_name = strip_ident_quotes(caps.get(1).unwrap().as_str());
    let alias = caps.get(2).map(|m| strip_ident_quotes(m.as_str()));

    let table = schema_tables
        .iter()
        .find(|t| t.name.eq_ignore_ascii_case(table_name))
        .ok_or_else(|| SqlcxError::ParseError {
            file: source_file.to_string(),
            message: format!(
                "table `{}` referenced in FROM/JOIN but not defined in schema",
                table_name
            ),
        })?;

    if let Some(a) = alias {
        map.insert_with_nullability(a, table, nullable);
        // Preserve bare table name if not already bound (so self-joins keep distinct alias entries).
        map.insert_if_absent(table_name, table, nullable);
    } else {
        map.insert_with_nullability(table_name, table, nullable);
    }
    Ok(())
}

/// Resolve a SELECT column list against either a single-table or multi-table FROM clause.
pub fn resolve_select_columns(
    sql: &str,
    table: Option<&TableDef>,
    schema_tables: &[TableDef],
    source_file: &str,
) -> Result<Vec<ColumnDef>> {
    resolve_select_columns_for_dialect(
        sql,
        table,
        schema_tables,
        &[],
        SqlDialect::Postgres,
        source_file,
    )
}

/// Resolve a SELECT column list with dialect-aware expression, aggregate, cast, and enum inference.
pub fn resolve_select_columns_for_dialect(
    sql: &str,
    table: Option<&TableDef>,
    schema_tables: &[TableDef],
    enums: &[EnumDef],
    dialect: SqlDialect,
    source_file: &str,
) -> Result<Vec<ColumnDef>> {
    let Some(cols_part) = extract_select_cols_part(sql) else {
        return Ok(Vec::new());
    };

    if has_outer_join(sql) {
        return resolve_multi_table_columns_for_dialect(
            cols_part,
            sql,
            schema_tables,
            enums,
            dialect,
            source_file,
        );
    }

    resolve_single_table_columns_for_dialect(
        cols_part,
        sql,
        table,
        schema_tables,
        enums,
        dialect,
        source_file,
    )
}

/// Resolve a SELECT column list against a multi-table JOIN context.
/// Rejects `SELECT *` across joins and unaliased/aliased field name collisions.
pub fn resolve_multi_table_columns(
    cols_part: &str,
    sql: &str,
    schema_tables: &[TableDef],
    source_file: &str,
) -> Result<Vec<ColumnDef>> {
    resolve_multi_table_columns_for_dialect(
        cols_part,
        sql,
        schema_tables,
        &[],
        SqlDialect::Postgres,
        source_file,
    )
}

pub fn resolve_multi_table_columns_for_dialect(
    cols_part: &str,
    sql: &str,
    schema_tables: &[TableDef],
    enums: &[EnumDef],
    dialect: SqlDialect,
    source_file: &str,
) -> Result<Vec<ColumnDef>> {
    if cols_part.trim() == "*" {
        return Err(SqlcxError::ParseError {
            file: source_file.to_string(),
            message:
                "SELECT * across multi-table JOINs is not supported: list qualified columns explicitly (e.g. users.id, orgs.slug)."
                    .to_string(),
        });
    }

    let alias_map = parse_join_clauses(sql, schema_tables, source_file)?;
    let exprs = split_column_defs(cols_part);
    let ctx = ExprContext {
        dialect,
        table: None,
        alias_map: Some(&alias_map),
        schema_tables,
        enums,
        source_file,
        is_multi_table: true,
    };

    let mut columns = Vec::with_capacity(exprs.len());
    for s in &exprs {
        let trimmed = s.trim();
        let (lhs, alias) = split_as_alias(trimmed);
        if is_qualified_column_ref(lhs) {
            columns.push(resolve_multi_table_select_column(
                trimmed,
                &alias_map,
                source_file,
            )?);
        } else if let Some(col) = infer_select_expression(lhs, alias, &ctx)? {
            columns.push(col);
        } else {
            columns.push(resolve_multi_table_select_column(
                trimmed,
                &alias_map,
                source_file,
            )?);
        }
    }

    reject_unaliased_collisions(&columns, source_file)?;

    Ok(columns)
}

/// Resolve a SELECT column list against a single-table query, supporting:
/// - `SELECT *` and `SELECT u.*` / `SELECT users.*`
/// - unqualified columns (`id`, `email AS user_email`)
/// - qualified columns (`u.id`, `users.email AS user_email`, `"u"."id"`, `` `u`.`id` ``, `[u].[id]`)
/// - aggregate and SQL expressions (`COUNT`, `SUM`, `AVG`, `MIN`, `MAX`, `COALESCE`, `CAST`, `::`, `EXISTS`, `CASE WHEN`)
pub fn resolve_single_table_columns(
    cols_part: &str,
    sql: &str,
    table: Option<&TableDef>,
    schema_tables: &[TableDef],
    source_file: &str,
) -> Result<Vec<ColumnDef>> {
    resolve_single_table_columns_for_dialect(
        cols_part,
        sql,
        table,
        schema_tables,
        &[],
        SqlDialect::Postgres,
        source_file,
    )
}

pub fn resolve_single_table_columns_for_dialect(
    cols_part: &str,
    sql: &str,
    table: Option<&TableDef>,
    schema_tables: &[TableDef],
    enums: &[EnumDef],
    dialect: SqlDialect,
    source_file: &str,
) -> Result<Vec<ColumnDef>> {
    let trimmed = cols_part.trim();
    if trimmed == "*" {
        return Ok(table.map(|t| t.columns.clone()).unwrap_or_default());
    }

    let alias_map = parse_join_clauses(sql, schema_tables, source_file).ok();
    let exprs = split_column_defs(trimmed);

    // If any select item is qualified, we need a valid alias map (or return the parse error).
    let has_qualified = exprs.iter().any(|expr| {
        let (lhs, _) = split_as_alias(expr);
        is_qualified_column_ref(lhs) || is_qualified_star(lhs)
    });

    let effective_map = if has_qualified {
        Some(match alias_map {
            Some(m) if !m.is_empty() => m,
            _ => parse_join_clauses(sql, schema_tables, source_file)?,
        })
    } else {
        alias_map
    };

    let ctx = ExprContext {
        dialect,
        table,
        alias_map: effective_map.as_ref(),
        schema_tables,
        enums,
        source_file,
        is_multi_table: false,
    };

    let mut resolved = Vec::new();
    for col_expr in &exprs {
        let (lhs, alias) = split_as_alias(col_expr);

        if is_qualified_star(lhs) {
            let (qual, _) = lhs.split_once('.').unwrap();
            let qual_clean = strip_ident_quotes(qual);
            let map = effective_map.as_ref().unwrap();
            let entry = map
                .lookup_entry(qual_clean)
                .ok_or_else(|| SqlcxError::ParseError {
                    file: source_file.to_string(),
                    message: format!(
                        "unknown table qualifier `{}` in expression `{}` (not in FROM clause)",
                        qual_clean,
                        col_expr.trim()
                    ),
                })?;
            resolved.extend(entry.table.columns.iter().cloned());
            continue;
        }

        if is_qualified_column_ref(lhs) {
            let map = effective_map.as_ref().unwrap();
            resolved.push(resolve_multi_table_select_column(
                col_expr,
                map,
                source_file,
            )?);
            continue;
        }

        if let Some(inferred) = infer_select_expression(lhs, alias, &ctx)? {
            resolved.push(inferred);
            continue;
        }

        if table.is_none() {
            continue;
        }

        let col_name = strip_ident_quotes(lhs).to_lowercase();
        let mut unknown = make_unknown_column(&col_name);
        if let Some(a) = alias {
            unknown.alias = Some(strip_ident_quotes(a).to_lowercase());
        }
        resolved.push(unknown);
    }

    if has_qualified {
        reject_unaliased_collisions(&resolved, source_file)?;
    }

    Ok(resolved)
}

fn is_valid_ident_part(s: &str) -> bool {
    let clean = strip_ident_quotes(s);
    !clean.is_empty() && clean.chars().all(|c| c.is_alphanumeric() || c == '_')
}

fn is_qualified_column_ref(lhs: &str) -> bool {
    let trimmed = lhs.trim();
    if trimmed.contains('(') || trimmed.contains(')') {
        return false;
    }
    let Some((q, c)) = trimmed.split_once('.') else {
        return false;
    };
    !c.contains('.') && is_valid_ident_part(q) && is_valid_ident_part(c)
}

fn is_qualified_star(lhs: &str) -> bool {
    let trimmed = lhs.trim();
    let Some((q, c)) = trimmed.split_once('.') else {
        return false;
    };
    is_valid_ident_part(q) && c.trim() == "*"
}

fn reject_unaliased_collisions(columns: &[ColumnDef], source_file: &str) -> Result<()> {
    // Value tuple: (actual column name, source table, whether user supplied an alias).
    let mut first_seen: HashMap<String, (String, String, bool)> = HashMap::new();
    for col in columns {
        let effective = col.alias.as_deref().unwrap_or(&col.name).to_lowercase();
        if let Some((prev_col, prev_source, prev_had_alias)) = first_seen.get(&effective) {
            let this_source = col.source_table.as_deref().unwrap_or("?").to_string();
            let this_col = &col.name;
            let this_had_alias = col.alias.is_some();

            let message = if *prev_had_alias || this_had_alias {
                format!(
                    "two selected columns produce the same field name `{effective}`: one or \
                     both use an explicit AS alias that collides. Choose distinct aliases \
                     so the generated row type has unique fields."
                )
            } else {
                format!(
                    "joined columns `{prev_source}.{prev_col}` and `{this_source}.{this_col}` \
                     produce the same field name. Add explicit `AS` aliases to disambiguate, \
                     e.g. `{prev_source}.{prev_col} AS {prev_source}_{prev_col}, \
                     {this_source}.{this_col} AS {this_source}_{this_col}`."
                )
            };
            return Err(SqlcxError::ParseError {
                file: source_file.to_string(),
                message,
            });
        }
        first_seen.insert(
            effective,
            (
                col.name.clone(),
                col.source_table.as_deref().unwrap_or("?").to_string(),
                col.alias.is_some(),
            ),
        );
    }
    Ok(())
}

/// Resolve a qualified select expression (like `users.id` or `u.name AS username`)
/// against an `AliasMap`. Propagates outer-join nullability and populates `source_table`.
pub fn resolve_multi_table_select_column(
    expr: &str,
    alias_map: &AliasMap<'_>,
    source_file: &str,
) -> Result<ColumnDef> {
    let trimmed = expr.trim();

    // Split optional `AS <alias>` suffix (case-insensitive).
    let (lhs, alias) = split_as_alias(trimmed);

    let (qualifier, col_name) = lhs.split_once('.').ok_or_else(|| SqlcxError::ParseError {
        file: source_file.to_string(),
        message: format!(
            "multi-table resolver requires qualified columns, got `{}`",
            trimmed
        ),
    })?;

    let qualifier = strip_ident_quotes(qualifier);
    let col_name = strip_ident_quotes(col_name);

    let entry = alias_map
        .lookup_entry(qualifier)
        .ok_or_else(|| SqlcxError::ParseError {
            file: source_file.to_string(),
            message: format!(
                "unknown table qualifier `{}` in expression `{}` (not in FROM/JOIN clause)",
                qualifier, trimmed
            ),
        })?;

    let column = entry
        .table
        .columns
        .iter()
        .find(|c| c.name.eq_ignore_ascii_case(col_name))
        .ok_or_else(|| SqlcxError::ParseError {
            file: source_file.to_string(),
            message: format!(
                "column `{}` not found on table `{}`",
                col_name, entry.table.name
            ),
        })?;

    Ok(ColumnDef {
        name: column.name.clone(),
        alias: alias.map(|a| strip_ident_quotes(a).to_string()),
        source_table: Some(entry.table.name.clone()),
        sql_type: column.sql_type.clone(),
        nullable: column.nullable || entry.nullable,
        has_default: column.has_default,
    })
}

pub(crate) fn split_as_alias(expr: &str) -> (&str, Option<&str>) {
    let masked = mask_sql_string_literals(expr);
    let bytes = masked.as_bytes();
    let mut depth = 0i32;
    let mut last_as_pos: Option<usize> = None;

    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'(' => depth += 1,
            b')' => depth = (depth - 1).max(0),
            _ if depth == 0
                && i > 0
                && bytes[i - 1].is_ascii_whitespace()
                && i + 2 < bytes.len()
                && bytes[i + 2].is_ascii_whitespace()
                && bytes[i..i + 2].eq_ignore_ascii_case(b"AS") =>
            {
                last_as_pos = Some(i);
                i += 2;
                continue;
            }
            _ => {}
        }
        i += 1;
    }

    if let Some(pos) = last_as_pos {
        let lhs = &expr[..pos];
        let raw_alias = expr[pos + 2..].trim();
        let clean_alias = strip_ident_quotes(raw_alias);
        if !clean_alias.is_empty() && clean_alias.chars().all(|c| c.is_alphanumeric() || c == '_') {
            return (lhs.trim(), Some(clean_alias));
        }
    }
    (expr.trim(), None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::{SqlType, SqlTypeCategory};

    fn col(name: &str) -> ColumnDef {
        ColumnDef {
            name: name.to_string(),
            alias: None,
            source_table: None,
            sql_type: SqlType {
                raw: "integer".to_string(),
                normalized: "integer".to_string(),
                category: SqlTypeCategory::Number,
                element_type: None,
                enum_name: None,
                enum_values: None,
                json_shape: None,
            },
            nullable: false,
            has_default: false,
        }
    }

    fn nullable_col(name: &str) -> ColumnDef {
        let mut c = col(name);
        c.nullable = true;
        c
    }

    fn table(name: &str, cols: &[&str]) -> TableDef {
        TableDef {
            name: name.to_string(),
            columns: cols.iter().map(|c| col(c)).collect(),
            primary_key: vec![],
            unique_constraints: vec![],
            kind: crate::ir::RelationKind::Table,
        }
    }

    #[test]
    fn parse_join_clauses_single_table_no_alias() {
        let tables = vec![table("users", &["id", "name"])];
        let map = parse_join_clauses("SELECT id FROM users", &tables, "q.sql").unwrap();
        assert_eq!(map.len(), 1);
        assert!(map.lookup("users").is_some());
        assert!(!map.is_nullable("users"));
    }

    #[test]
    fn parse_join_clauses_single_table_with_alias() {
        let tables = vec![table("users", &["id"])];
        let map = parse_join_clauses("SELECT u.id FROM users u", &tables, "q.sql").unwrap();
        assert_eq!(map.len(), 2);
        assert!(map.lookup("users").is_some());
        assert!(map.lookup("u").is_some());
    }

    #[test]
    fn parse_join_clauses_inner_join() {
        let tables = vec![table("users", &["id"]), table("orgs", &["id", "slug"])];
        let sql = "SELECT u.id, o.slug FROM users u INNER JOIN orgs o ON u.org_id = o.id";
        let map = parse_join_clauses(sql, &tables, "q.sql").unwrap();
        assert!(map.lookup("u").is_some());
        assert!(map.lookup("o").is_some());
        assert_eq!(map.lookup("u").unwrap().name, "users");
        assert_eq!(map.lookup("o").unwrap().name, "orgs");
        assert!(!map.is_nullable("u"));
        assert!(!map.is_nullable("o"));
    }

    #[test]
    fn parse_join_clauses_left_join_propagates_nullability() {
        let tables = vec![table("users", &["id"]), table("orgs", &["id", "slug"])];
        for join_kw in ["LEFT JOIN", "LEFT OUTER JOIN"] {
            let sql =
                format!("SELECT u.id, o.slug FROM users u {join_kw} orgs o ON u.org_id = o.id");
            let cols = resolve_multi_table_columns("u.id, o.slug", &sql, &tables, "q.sql").unwrap();
            assert!(!cols[0].nullable, "left side stays non-null for {join_kw}");
            assert!(
                cols[1].nullable,
                "right side becomes nullable for {join_kw}"
            );
        }
    }

    #[test]
    fn parse_join_clauses_right_join_propagates_nullability() {
        let tables = vec![table("users", &["id"]), table("orgs", &["id", "slug"])];
        for join_kw in ["RIGHT JOIN", "RIGHT OUTER JOIN"] {
            let sql =
                format!("SELECT u.id, o.slug FROM users u {join_kw} orgs o ON u.org_id = o.id");
            let cols = resolve_multi_table_columns("u.id, o.slug", &sql, &tables, "q.sql").unwrap();
            assert!(cols[0].nullable, "left side becomes nullable for {join_kw}");
            assert!(!cols[1].nullable, "right side stays non-null for {join_kw}");
        }
    }

    #[test]
    fn parse_join_clauses_full_outer_join_propagates_nullability() {
        let tables = vec![table("users", &["id"]), table("orgs", &["id", "slug"])];
        for join_kw in ["FULL JOIN", "FULL OUTER JOIN"] {
            let sql =
                format!("SELECT u.id, o.slug FROM users u {join_kw} orgs o ON u.org_id = o.id");
            let cols = resolve_multi_table_columns("u.id, o.slug", &sql, &tables, "q.sql").unwrap();
            assert!(cols[0].nullable, "left side becomes nullable for {join_kw}");
            assert!(
                cols[1].nullable,
                "right side becomes nullable for {join_kw}"
            );
        }
    }

    #[test]
    fn chained_joins_propagate_nullability_left_to_right() {
        let tables = vec![
            table("users", &["id", "org_id"]),
            table("orgs", &["id", "slug", "plan_id"]),
            table("plans", &["id", "tier"]),
        ];
        // INNER then LEFT: users + orgs non-null, plans nullable
        let sql = "SELECT u.id, o.slug, p.tier FROM users u INNER JOIN orgs o ON u.org_id = o.id LEFT JOIN plans p ON o.plan_id = p.id";
        let cols =
            resolve_multi_table_columns("u.id, o.slug, p.tier", sql, &tables, "q.sql").unwrap();
        assert!(!cols[0].nullable);
        assert!(!cols[1].nullable);
        assert!(cols[2].nullable);

        // LEFT then RIGHT: users + orgs become nullable, plans non-null
        let sql2 = "SELECT u.id, o.slug, p.tier FROM users u LEFT JOIN orgs o ON u.org_id = o.id RIGHT JOIN plans p ON o.plan_id = p.id";
        let cols2 =
            resolve_multi_table_columns("u.id, o.slug, p.tier", sql2, &tables, "q.sql").unwrap();
        assert!(cols2[0].nullable);
        assert!(cols2[1].nullable);
        assert!(!cols2[2].nullable);
    }

    #[test]
    fn self_join_left_preserves_distinct_alias_nullability() {
        let tables = vec![table("users", &["id", "name", "manager_id"])];
        let sql = "SELECT u.name, m.name AS manager_name FROM users u LEFT JOIN users m ON u.manager_id = m.id";
        let cols =
            resolve_multi_table_columns("u.name, m.name AS manager_name", sql, &tables, "q.sql")
                .unwrap();
        assert!(!cols[0].nullable);
        assert!(cols[1].nullable);
        assert_eq!(cols[1].alias.as_deref(), Some("manager_name"));
    }

    #[test]
    fn inner_join_preserves_schema_nullable_column() {
        let mut users = table("users", &["id"]);
        users.columns.push(nullable_col("bio"));
        let tables = vec![users, table("orgs", &["id", "slug"])];
        let sql = "SELECT u.bio, o.slug FROM users u INNER JOIN orgs o ON u.id = o.id";
        let cols = resolve_multi_table_columns("u.bio, o.slug", sql, &tables, "q.sql").unwrap();
        assert!(cols[0].nullable);
        assert!(!cols[1].nullable);
    }

    #[test]
    fn parse_join_clauses_rejects_using_cross_natural_and_bare_outer() {
        let tables = vec![table("users", &["id"]), table("orgs", &["id"])];
        for sql in [
            "SELECT u.id FROM users u JOIN orgs o USING (id)",
            "SELECT u.id FROM users u CROSS JOIN orgs o",
            "SELECT u.id FROM users u NATURAL JOIN orgs o",
            "SELECT u.id FROM users u NATURAL INNER JOIN orgs o",
            "SELECT u.id FROM users u NATURAL LEFT OUTER JOIN orgs o",
            "SELECT u.id FROM users u OUTER JOIN orgs o ON u.id = o.id",
        ] {
            let err = parse_join_clauses(sql, &tables, "q.sql").unwrap_err();
            assert!(
                err.to_string().contains("unsupported join flavor"),
                "sql={sql}, err={err}"
            );
        }
    }

    #[test]
    fn parse_join_clauses_errors_on_unknown_table() {
        let tables = vec![table("users", &["id"])];
        let sql = "SELECT u.id FROM users u INNER JOIN ghost g ON u.x = g.x";
        let err = parse_join_clauses(sql, &tables, "q.sql").unwrap_err();
        assert!(err.to_string().contains("ghost"));
        assert!(err.to_string().contains("not defined in schema"));
    }

    #[test]
    fn resolve_single_table_qualified_selects_and_star() {
        let tables = vec![table("users", &["id", "email"])];
        let sql = "SELECT u.id, u.email AS user_email FROM users u WHERE u.id = $1";
        let cols = resolve_select_columns(sql, Some(&tables[0]), &tables, "q.sql").unwrap();
        assert_eq!(cols.len(), 2);
        assert_eq!(cols[0].name, "id");
        assert_eq!(cols[0].source_table.as_deref(), Some("users"));
        assert_eq!(cols[1].name, "email");
        assert_eq!(cols[1].alias.as_deref(), Some("user_email"));
        assert_eq!(cols[1].source_table.as_deref(), Some("users"));

        let star_sql = "SELECT u.* FROM users u";
        let star_cols =
            resolve_select_columns(star_sql, Some(&tables[0]), &tables, "q.sql").unwrap();
        assert_eq!(star_cols.len(), 2);

        let bad_sql = "SELECT ghost.id FROM users u";
        let err = resolve_select_columns(bad_sql, Some(&tables[0]), &tables, "q.sql").unwrap_err();
        assert!(err.to_string().contains("unknown table qualifier `ghost`"));
    }

    #[test]
    fn resolve_multi_table_by_table_name() {
        let tables = vec![table("users", &["id", "email"])];
        let map = parse_join_clauses("SELECT * FROM users", &tables, "q.sql").unwrap();
        let col = resolve_multi_table_select_column("users.email", &map, "q.sql").unwrap();
        assert_eq!(col.name, "email");
        assert_eq!(col.source_table.as_deref(), Some("users"));
        assert_eq!(col.alias, None);
    }

    #[test]
    fn resolve_multi_table_by_alias() {
        let tables = vec![table("users", &["id"]), table("orgs", &["slug"])];
        let sql = "SELECT u.id, o.slug FROM users u INNER JOIN orgs o ON u.org_id = o.id";
        let map = parse_join_clauses(sql, &tables, "q.sql").unwrap();
        let col = resolve_multi_table_select_column("o.slug", &map, "q.sql").unwrap();
        assert_eq!(col.name, "slug");
        assert_eq!(col.source_table.as_deref(), Some("orgs"));
    }

    #[test]
    fn resolve_multi_table_with_as_alias() {
        let tables = vec![table("users", &["id"])];
        let map = parse_join_clauses("SELECT * FROM users u", &tables, "q.sql").unwrap();
        let col = resolve_multi_table_select_column("u.id AS user_id", &map, "q.sql").unwrap();
        assert_eq!(col.name, "id");
        assert_eq!(col.alias.as_deref(), Some("user_id"));
        assert_eq!(col.source_table.as_deref(), Some("users"));
    }

    #[test]
    fn resolve_multi_table_with_mixed_case_as() {
        let tables = vec![table("users", &["id"])];
        let map = parse_join_clauses("SELECT * FROM users u", &tables, "q.sql").unwrap();
        for form in ["u.id As user_id", "u.id aS user_id", "u.id as user_id"] {
            let col = resolve_multi_table_select_column(form, &map, "q.sql").unwrap();
            assert_eq!(col.name, "id", "form={form}");
            assert_eq!(col.alias.as_deref(), Some("user_id"), "form={form}");
        }
    }

    #[test]
    fn split_as_alias_does_not_panic_on_non_ascii() {
        let (lhs, alias) = split_as_alias("u.name_İ AS user_name");
        assert_eq!(lhs, "u.name_İ");
        assert_eq!(alias, Some("user_name"));
    }

    #[test]
    fn parse_join_clauses_does_not_panic_on_non_ascii_on_clause() {
        let tables = vec![table("users", &["id"]), table("orgs", &["id"])];
        let sql = "SELECT u.id FROM users u INNER JOIN orgs o ON u.İd = o.id";
        let map = parse_join_clauses(sql, &tables, "q.sql").unwrap();
        assert!(map.lookup("u").is_some());
        assert!(map.lookup("o").is_some());
    }

    #[test]
    fn has_outer_join_true_when_from_contains_join() {
        assert!(has_outer_join(
            "SELECT u.id FROM users u INNER JOIN orgs o ON u.org_id = o.id"
        ));
        assert!(has_outer_join(
            "SELECT u.id FROM users u LEFT OUTER JOIN orgs o ON u.org_id = o.id"
        ));
    }

    #[test]
    fn has_outer_join_false_when_no_from() {
        assert!(!has_outer_join("INSERT INTO users VALUES (1, 'foo')"));
    }

    #[test]
    fn has_outer_join_false_when_join_only_in_subquery() {
        let sql = "SELECT id FROM users WHERE id IN (SELECT user_id FROM orgs INNER JOIN something ON orgs.id = something.org_id)";
        assert!(!has_outer_join(sql));
    }

    #[test]
    fn resolve_multi_table_errors_on_unknown_qualifier() {
        let tables = vec![table("users", &["id"])];
        let map = parse_join_clauses("SELECT * FROM users", &tables, "q.sql").unwrap();
        let err = resolve_multi_table_select_column("orgs.id", &map, "q.sql").unwrap_err();
        assert!(err.to_string().contains("unknown table qualifier"));
    }

    #[test]
    fn resolve_multi_table_errors_on_unknown_column() {
        let tables = vec![table("users", &["id"])];
        let map = parse_join_clauses("SELECT * FROM users", &tables, "q.sql").unwrap();
        let err = resolve_multi_table_select_column("users.ghost", &map, "q.sql").unwrap_err();
        assert!(err.to_string().contains("column `ghost` not found"));
    }

    #[test]
    fn rejects_unaliased_collision() {
        let tables = vec![table("users", &["id"]), table("orgs", &["id"])];
        let sql = "SELECT users.id, orgs.id FROM users INNER JOIN orgs ON users.id = orgs.id";
        let err =
            resolve_multi_table_columns("users.id, orgs.id", sql, &tables, "q.sql").unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("produce the same field name"));
        assert!(msg.contains("AS"));
        assert!(msg.contains("users_id"));
    }

    #[test]
    fn accepts_colliding_columns_with_aliases() {
        let tables = vec![table("users", &["id"]), table("orgs", &["id"])];
        let sql = "SELECT users.id AS user_id, orgs.id AS org_id FROM users INNER JOIN orgs ON users.id = orgs.id";
        let cols = resolve_multi_table_columns(
            "users.id AS user_id, orgs.id AS org_id",
            sql,
            &tables,
            "q.sql",
        )
        .unwrap();
        assert_eq!(cols.len(), 2);
        assert_eq!(cols[0].alias.as_deref(), Some("user_id"));
        assert_eq!(cols[1].alias.as_deref(), Some("org_id"));
    }

    #[test]
    fn accepts_distinct_names_without_aliases() {
        let tables = vec![table("users", &["id"]), table("orgs", &["slug"])];
        let sql = "SELECT users.id, orgs.slug FROM users INNER JOIN orgs ON users.id = orgs.id";
        let cols =
            resolve_multi_table_columns("users.id, orgs.slug", sql, &tables, "q.sql").unwrap();
        assert_eq!(cols.len(), 2);
    }

    #[test]
    fn rejects_alias_collision_with_non_column_message() {
        let tables = vec![table("users", &["id"]), table("orgs", &["id"])];
        let sql = "SELECT users.id AS uid, orgs.id AS uid FROM users INNER JOIN orgs ON users.id = orgs.id";
        let err =
            resolve_multi_table_columns("users.id AS uid, orgs.id AS uid", sql, &tables, "q.sql")
                .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("field name `uid`"), "msg: {msg}");
        assert!(
            !msg.contains("users.uid"),
            "must not reference alias as column: {msg}"
        );
        assert!(
            !msg.contains("orgs.uid"),
            "must not reference alias as column: {msg}"
        );
    }
}
