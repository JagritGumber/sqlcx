pub mod compound;
pub mod cte;
pub(crate) mod ddl;
pub mod diagnostics;
pub mod expr;
pub mod joins;
pub mod mysql;
pub mod named_params;
pub mod postgres;
pub mod sqlite;
pub mod upsert;
pub mod views;

use std::collections::HashMap;
use std::sync::LazyLock;

use regex::Regex;

use crate::annotations::extract_annotations;
use crate::error::Result;
use crate::ir::{
    ColumnDef, EnumDef, ParamDef, QueryCommand, QueryDef, SqlType, SqlTypeCategory, TableDef,
};
use crate::param_naming::{RawParam, resolve_param_names};
use crate::parser::joins::AliasMap;

pub trait DatabaseParser {
    fn parse_schema(&self, sql: &str) -> Result<(Vec<TableDef>, Vec<EnumDef>)>;
    fn parse_queries(
        &self,
        sql: &str,
        tables: &[TableDef],
        enums: &[EnumDef],
        source_file: &str,
    ) -> Result<Vec<QueryDef>>;
}

pub fn resolve_parser(name: &str) -> Result<Box<dyn DatabaseParser>> {
    match name {
        "postgres" => Ok(Box::new(postgres::PostgresParser::new())),
        "mysql" => Ok(Box::new(mysql::MySqlParser::new())),
        "sqlite" => Ok(Box::new(sqlite::SqliteParser::new())),
        _ => Err(crate::error::SqlcxError::UnknownParser(name.to_string())),
    }
}

pub(crate) fn strip_ident_quotes(s: &str) -> &str {
    let t = s.trim();
    if t.len() >= 2
        && ((t.starts_with('"') && t.ends_with('"'))
            || (t.starts_with('`') && t.ends_with('`'))
            || (t.starts_with('[') && t.ends_with(']')))
    {
        return &t[1..t.len() - 1];
    }
    t
}

// ── Shared regex for split_query_blocks ──────────────────────────────────────

static QUERY_HEADER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"--\s*name:\s*(\w+)\s+:(one|many|execresult|exec|batchexec)").unwrap()
});

static INSERT_HEADER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?is)\bINSERT\s+(?:(?:OR\s+(?:REPLACE|IGNORE|ABORT|FAIL|ROLLBACK)|IGNORE)\s+)?INTO\s+(?:[`"\[]?\w+[`"\]]?\.)?[`"\[]?\w+[`"\]]?(?:\s+AS\s+[`"\[]?\w+[`"\]]?)?\s*\(\s*([\w\s,`"\[\]]+)\s*\)\s*VALUES\s*\("#,
    )
    .unwrap()
});

static SHARED_FROM_TABLE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)(?:FROM|INTO|UPDATE)\s+(?:[`"\[]?\w+[`"\]]?\.)?[`"\[]?(\w+)[`"\]]?"#).unwrap()
});

static OUTER_FROM_FIRST_TABLE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?is)^\s*(?:[`"\[]?\w+[`"\]]?\.)?([`"\[]?\w+[`"\]]?)"#).unwrap()
});

static SHARED_RETURNING_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bRETURNING\s+([\s\S]+?)(?:;?\s*)$").unwrap());

static SHARED_QMARK_WHERE_PARAM_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)(?:(\w+)\s*\(\s*(?:[`"\[]?(\w+)[`"\]]?\.)?[`"\[]?(\w+)[`"\]]?\s*\)|(?:[`"\[]?(\w+)[`"\]]?\.)?[`"\[]?(\w+)[`"\]]?)\s*(?:=|!=|<>|<=?|>=?|(?:NOT\s+)?(?:I?LIKE|IN|IS))\s*\?"#,
    )
    .unwrap()
});

static SHARED_QMARK_LIMIT_OFFSET_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(?:LIMIT|OFFSET)\s+\?").unwrap());

static UPDATE_SET_HEAD_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)^\s*UPDATE\s+[\s\S]+?\bSET\b").unwrap());

static UPDATE_ASSIGN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"^\s*([`"\[]?[A-Za-z_][A-Za-z0-9_]*[`"\]]?)\s*=\s*([\s\S]+)$"#).unwrap()
});

// ── Shared utilities ─────────────────────────────────────────────────────────

/// Mask the contents of single-quoted SQL string literals with ASCII spaces of
/// the exact same byte length (preserving `''` escaped quotes). All byte
/// offsets outside string literals stay identical to the original SQL.
pub(crate) fn mask_sql_string_literals(sql: &str) -> String {
    let mut out = String::with_capacity(sql.len());
    let mut chars = sql.chars().peekable();
    let mut in_string = false;

    while let Some(c) = chars.next() {
        if c == '\'' {
            if in_string && chars.peek() == Some(&'\'') {
                // Escaped quote `''` inside string literal: replace both with spaces
                chars.next();
                out.push_str("  ");
                continue;
            }
            in_string = !in_string;
            out.push('\'');
            continue;
        }
        if in_string {
            for _ in 0..c.len_utf8() {
                out.push(' ');
            }
        } else {
            out.push(c);
        }
    }

    out
}

/// Mask single-quoted string literals AND quoted identifiers (`"..."`, `` `...` ``, `[...]`)
/// with ASCII spaces of the exact same byte length so keyword scanners do not mistake
/// reserved-keyword column/table names like `"from"`, `"select"`, or `` `where` `` for SQL clauses.
pub(crate) fn mask_sql_literals_and_quoted_idents(sql: &str) -> String {
    let mut out = String::with_capacity(sql.len());
    let mut chars = sql.chars().peekable();
    let mut quote: Option<char> = None;

    while let Some(c) = chars.next() {
        match quote {
            Some(q) => {
                let close = if q == '[' { ']' } else { q };
                if c == close {
                    if q != '[' && chars.peek() == Some(&close) {
                        chars.next();
                        out.push_str("  ");
                        continue;
                    }
                    quote = None;
                    out.push(c);
                } else {
                    for _ in 0..c.len_utf8() {
                        out.push(' ');
                    }
                }
            }
            None => {
                if matches!(c, '\'' | '"' | '`' | '[') {
                    quote = Some(c);
                }
                out.push(c);
            }
        }
    }

    out
}

pub(crate) type InsertValueBinding = (String, usize, String);

/// Extract column list and `(column_name, byte_offset, value_expr)` bindings across one or
/// more `VALUES (...), (...)` tuples in an `INSERT INTO tbl (cols) VALUES (...)` statement.
pub(crate) fn extract_insert_value_bindings(
    masked_sql: &str,
) -> Option<(Vec<String>, Vec<InsertValueBinding>)> {
    let cap = INSERT_HEADER_RE.captures(masked_sql)?;
    let cols: Vec<String> = cap[1]
        .split(',')
        .map(|s| strip_ident_quotes(s).to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();

    let mut cursor = cap.get(0)?.end();
    let mut bindings = Vec::new();

    loop {
        let tail = &masked_sql[cursor..];
        let mut depth = 1i32;
        let mut end_offset = None;
        for (idx, ch) in tail.char_indices() {
            match ch {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        end_offset = Some(idx);
                        break;
                    }
                }
                _ => {}
            }
        }

        let tuple_end = end_offset?;
        let values_body = &tail[..tuple_end];
        let mut part_start = 0usize;
        let mut col_idx = 0usize;
        let mut d = 0i32;

        for (idx, ch) in values_body.char_indices() {
            match ch {
                '(' => d += 1,
                ')' => d -= 1,
                ',' if d == 0 => {
                    let slice = &values_body[part_start..idx];
                    let trimmed = slice.trim();
                    if !trimmed.is_empty() {
                        if let Some(col) = cols.get(col_idx) {
                            let lead = slice.len() - slice.trim_start().len();
                            bindings.push((
                                col.clone(),
                                cursor + part_start + lead,
                                trimmed.to_string(),
                            ));
                        }
                        col_idx += 1;
                    }
                    part_start = idx + 1;
                }
                _ => {}
            }
        }
        let slice = &values_body[part_start..];
        let trimmed = slice.trim();
        if !trimmed.is_empty()
            && let Some(col) = cols.get(col_idx)
        {
            let lead = slice.len() - slice.trim_start().len();
            bindings.push((col.clone(), cursor + part_start + lead, trimmed.to_string()));
        }

        // Check for another `, (...)` row tuple in multi-row INSERT VALUES
        let after_tuple = &masked_sql[cursor + tuple_end + 1..];
        let ws1 = after_tuple.len() - after_tuple.trim_start().len();
        let after_ws1 = &after_tuple[ws1..];
        if let Some(after_comma) = after_ws1.strip_prefix(',') {
            let ws2 = after_comma.len() - after_comma.trim_start().len();
            let after_ws2 = &after_comma[ws2..];
            if after_ws2.starts_with('(') {
                cursor = cursor + tuple_end + 1 + ws1 + 1 + ws2 + 1;
                continue;
            }
        }
        break;
    }

    Some((cols, bindings))
}

/// Extract column list and per-value expression list from an `INSERT INTO tbl (cols) VALUES (...)`
/// statement, supporting arbitrary expressions (functions, literals, nested parens) inside VALUES.
pub(crate) fn extract_insert_cols_and_values(
    masked_sql: &str,
) -> Option<(Vec<String>, Vec<String>)> {
    let (cols, bindings) = extract_insert_value_bindings(masked_sql)?;
    Some((cols, bindings.into_iter().map(|(_, _, v)| v).collect()))
}

pub(crate) fn find_from_table_in_sql<'a>(
    sql: &str,
    tables: &'a [TableDef],
) -> Option<&'a TableDef> {
    let masked = mask_sql_string_literals(sql);
    let trimmed_start = masked.trim_start();
    let starts_with_select = trimmed_start.len() >= 6
        && trimmed_start[..6].eq_ignore_ascii_case("SELECT")
        && trimmed_start
            .as_bytes()
            .get(6)
            .is_none_or(|b| !b.is_ascii_alphanumeric() && *b != b'_');
    if starts_with_select
        && let Some(from_body) = crate::parser::joins::extract_outer_from_body(&masked)
        && let Some(cap) = OUTER_FROM_FIRST_TABLE_RE.captures(from_body)
    {
        let table_name = strip_ident_quotes(&cap[1]).to_lowercase();
        if let Some(tbl) = tables.iter().rev().find(|t| t.name == table_name) {
            return Some(tbl);
        }
    }
    let cap = SHARED_FROM_TABLE_RE.captures(&masked)?;
    let table_name = cap[1].to_lowercase();
    tables.iter().rev().find(|t| t.name == table_name)
}

/// Find `(start, end)` byte spans of parenthesized `(SELECT ...)` or `(WITH ...)`
/// subqueries inside a string-masked SQL slice, so parameter inference can resolve
/// table-scoped columns inside scalar/EXISTS/IN subqueries.
pub(crate) fn extract_subquery_spans(masked_sql: &str) -> Vec<(usize, usize)> {
    let bytes = masked_sql.as_bytes();
    let mut spans = Vec::new();
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'(' {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            let starts_select = j + 6 <= bytes.len()
                && bytes[j..j + 6].eq_ignore_ascii_case(b"SELECT")
                && bytes
                    .get(j + 6)
                    .is_none_or(|b| !b.is_ascii_alphanumeric() && *b != b'_');
            let starts_with = j + 4 <= bytes.len()
                && bytes[j..j + 4].eq_ignore_ascii_case(b"WITH")
                && bytes
                    .get(j + 4)
                    .is_none_or(|b| !b.is_ascii_alphanumeric() && *b != b'_');

            if starts_select || starts_with {
                let mut depth = 1i32;
                let mut k = i + 1;
                while k < bytes.len() && depth > 0 {
                    match bytes[k] {
                        b'(' => depth += 1,
                        b')' => depth -= 1,
                        _ => {}
                    }
                    if depth == 0 {
                        spans.push((i + 1, k));
                        break;
                    }
                    k += 1;
                }
            }
        }
        i += 1;
    }

    spans
}

pub(crate) fn resolve_returning_columns_in_sql(
    sql: &str,
    table: Option<&TableDef>,
    schema_tables: &[TableDef],
    enums: &[EnumDef],
    dialect: crate::parser::expr::SqlDialect,
    source_file: &str,
) -> Result<Option<Vec<ColumnDef>>> {
    let Some(cap) = SHARED_RETURNING_RE.captures(sql) else {
        return Ok(None);
    };
    let cols_part = cap[1].trim();
    let Some(table) = table else {
        return Ok(Some(Vec::new()));
    };

    let masked = mask_sql_string_literals(sql);
    let target_alias = crate::parser::upsert::extract_insert_target_alias(&masked);
    let mut alias_map = AliasMap::new();
    alias_map.insert(&table.name, table);
    if let Some(ref alias) = target_alias {
        alias_map.insert(alias, table);
    }

    let expr_ctx = crate::parser::expr::ExprContext {
        dialect,
        table: Some(table),
        alias_map: Some(&alias_map),
        schema_tables,
        enums,
        source_file,
        is_multi_table: false,
    };

    let mut returns = Vec::new();
    for item in split_column_defs(cols_part) {
        let trimmed = item.trim();
        if trimmed == "*" {
            returns.extend(table.columns.clone());
            continue;
        }
        if let Some(prefix) = trimmed.strip_suffix(".*") {
            let qual = strip_ident_quotes(prefix).to_lowercase();
            if qual == table.name || target_alias.as_deref() == Some(qual.as_str()) {
                returns.extend(table.columns.clone());
                continue;
            }
        }

        let (lhs, explicit_alias) = crate::parser::joins::split_as_alias(trimmed);
        let lhs_trimmed = lhs.trim();

        // Direct qualified column reference: `tbl.col` or `alias.col`
        if let Some((qual_raw, col_raw)) = lhs_trimmed.split_once('.')
            && !lhs_trimmed.contains('(')
            && !lhs_trimmed.contains(' ')
        {
            let qual = strip_ident_quotes(qual_raw).to_lowercase();
            let col_name = strip_ident_quotes(col_raw).to_lowercase();
            if (qual == table.name || target_alias.as_deref() == Some(qual.as_str()))
                && let Some(found) = table.columns.iter().find(|c| c.name == col_name)
            {
                let mut col = found.clone();
                if let Some(a) = explicit_alias {
                    col.alias = Some(strip_ident_quotes(a).to_lowercase());
                }
                returns.push(col);
                continue;
            }
        }

        // Direct bare column reference
        let bare = strip_ident_quotes(lhs_trimmed).to_lowercase();
        if let Some(found) = table.columns.iter().find(|c| c.name == bare) {
            let mut col = found.clone();
            if let Some(a) = explicit_alias {
                col.alias = Some(strip_ident_quotes(a).to_lowercase());
            }
            returns.push(col);
            continue;
        }

        // General SQL expression (e.g. COALESCE(...), CAST(...), (xmax = 0) AS inserted)
        if let Some(inferred) =
            crate::parser::expr::infer_select_expression(lhs_trimmed, explicit_alias, &expr_ctx)?
        {
            returns.push(inferred);
            continue;
        }

        let mut col = make_unknown_column(&bare);
        if let Some(a) = explicit_alias {
            col.alias = Some(strip_ident_quotes(a).to_lowercase());
        }
        returns.push(col);
    }

    Ok(Some(returns))
}

static SLICE_LHS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)(?:(\w+)\s*\(\s*(?:[`"\[]?(\w+)[`"\]]?\.)?[`"\[]?(\w+)[`"\]]?\s*\)|(?:[`"\[]?(\w+)[`"\]]?\.)?[`"\[]?(\w+)[`"\]]?)\s*(?:NOT\s+)?IN\s*\(\s*$"#,
    )
    .unwrap()
});

pub(crate) fn make_array_type(inner: SqlType) -> SqlType {
    if inner.element_type.is_some() {
        return inner;
    }
    SqlType {
        raw: format!("{}[]", inner.raw),
        normalized: format!("{}[]", inner.normalized),
        category: inner.category.clone(),
        element_type: Some(Box::new(inner)),
        enum_name: None,
        enum_values: None,
        json_shape: None,
    }
}

fn apply_array_transform(
    col_type: SqlType,
    wrap_as_array: bool,
    unwrap_array_element: bool,
) -> SqlType {
    if wrap_as_array {
        make_array_type(col_type)
    } else if unwrap_array_element {
        if let Some(elem) = col_type.element_type {
            *elem
        } else {
            col_type
        }
    } else {
        col_type
    }
}

#[derive(Clone, Debug)]
pub(crate) struct InferredParamCol {
    pub qualifier: Option<String>,
    pub column: String,
    pub resolved_type: Option<SqlType>,
    pub wrap_as_array: bool,
    pub unwrap_array_element: bool,
    pub is_slice: bool,
    pub explicit_name: Option<String>,
    pub nullable: bool,
}

impl InferredParamCol {
    pub(crate) fn new(qualifier: Option<String>, column: String) -> Self {
        Self {
            qualifier,
            column,
            resolved_type: None,
            wrap_as_array: false,
            unwrap_array_element: false,
            is_slice: false,
            explicit_name: None,
            nullable: false,
        }
    }

    pub(crate) fn new_array(qualifier: Option<String>, column: String) -> Self {
        Self {
            qualifier,
            column,
            resolved_type: None,
            wrap_as_array: true,
            unwrap_array_element: false,
            is_slice: false,
            explicit_name: None,
            nullable: false,
        }
    }

    pub(crate) fn new_element(qualifier: Option<String>, column: String) -> Self {
        Self {
            qualifier,
            column,
            resolved_type: None,
            wrap_as_array: false,
            unwrap_array_element: true,
            is_slice: false,
            explicit_name: None,
            nullable: false,
        }
    }

    pub(crate) fn new_slice(qualifier: Option<String>, column: String, slice_name: String) -> Self {
        Self {
            qualifier,
            column,
            resolved_type: None,
            wrap_as_array: true,
            unwrap_array_element: false,
            is_slice: true,
            explicit_name: Some(slice_name),
            nullable: false,
        }
    }

    pub(crate) fn new_typed(column: String, sql_type: SqlType) -> Self {
        Self {
            qualifier: None,
            column,
            resolved_type: Some(sql_type),
            wrap_as_array: false,
            unwrap_array_element: false,
            is_slice: false,
            explicit_name: None,
            nullable: false,
        }
    }
}

pub(crate) fn make_bigint_type() -> SqlType {
    SqlType {
        raw: "bigint".to_string(),
        normalized: "bigint".to_string(),
        category: SqlTypeCategory::Number,
        element_type: None,
        enum_name: None,
        enum_values: None,
        json_shape: None,
    }
}

/// Extract `(column_name, expr_byte_offset, expr_text)` assignments from an `UPDATE ... SET ...`
/// clause in a string-masked SQL statement.
pub(crate) fn extract_update_set_assignments(masked_sql: &str) -> Vec<(String, usize, String)> {
    let Some(m) = UPDATE_SET_HEAD_RE.find(masked_sql) else {
        return Vec::new();
    };
    let set_start = m.end();
    let tail = &masked_sql[set_start..];
    let bytes = tail.as_bytes();
    let mut depth = 0i32;
    let mut set_end = bytes.len();

    let is_word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let kw_at = |pos: usize, kw: &[u8]| -> bool {
        if pos + kw.len() > bytes.len() {
            return false;
        }
        if pos > 0 && is_word(bytes[pos - 1]) {
            return false;
        }
        if pos + kw.len() < bytes.len() && is_word(bytes[pos + kw.len()]) {
            return false;
        }
        bytes[pos..pos + kw.len()].eq_ignore_ascii_case(kw)
    };

    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'(' => depth += 1,
            b')' => depth = (depth - 1).max(0),
            b';' if depth == 0 => {
                set_end = i;
                break;
            }
            _ if depth == 0
                && (kw_at(i, b"WHERE") || kw_at(i, b"FROM") || kw_at(i, b"RETURNING")) =>
            {
                set_end = i;
                break;
            }
            _ => {}
        }
    }

    let body = &tail[..set_end];
    let mut result = Vec::new();
    let mut part_start = 0usize;
    depth = 0;

    let push_part = |part: &str, abs_start: usize, out: &mut Vec<(String, usize, String)>| {
        if let Some(cap) = UPDATE_ASSIGN_RE.captures(part) {
            let col = strip_ident_quotes(&cap[1]).to_lowercase();
            let expr_match = cap.get(2).unwrap();
            let expr_text = expr_match.as_str().trim().to_string();
            let lead = expr_match.as_str().len() - expr_match.as_str().trim_start().len();
            out.push((col, abs_start + expr_match.start() + lead, expr_text));
        }
    };

    for (idx, ch) in body.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => depth = (depth - 1).max(0),
            ',' if depth == 0 => {
                push_part(&body[part_start..idx], set_start + part_start, &mut result);
                part_start = idx + 1;
            }
            _ => {}
        }
    }
    push_part(&body[part_start..], set_start + part_start, &mut result);

    result
}

/// Apply named-parameter metadata (`sqlc.arg`, `sqlc.narg`, `@name`) onto inferred params.
pub(crate) fn apply_named_param_meta(
    inferred: &mut HashMap<u32, InferredParamCol>,
    named_meta: &HashMap<u32, crate::parser::named_params::NamedParamMeta>,
) {
    for (&idx, meta) in named_meta {
        inferred
            .entry(idx)
            .and_modify(|inf| {
                inf.explicit_name = Some(meta.name.clone());
                inf.nullable = meta.nullable;
            })
            .or_insert_with(|| InferredParamCol {
                qualifier: None,
                column: meta.name.to_lowercase(),
                resolved_type: None,
                wrap_as_array: false,
                unwrap_array_element: false,
                is_slice: false,
                explicit_name: Some(meta.name.clone()),
                nullable: meta.nullable,
            });
    }
}

pub(crate) fn resolve_inferred_param_types(
    inferred: &mut HashMap<u32, InferredParamCol>,
    table: Option<&TableDef>,
    alias_map: Option<&AliasMap<'_>>,
) {
    for inf in inferred.values_mut() {
        if inf.resolved_type.is_some() {
            continue;
        }
        let target_table = inf
            .qualifier
            .as_deref()
            .and_then(|q| alias_map.and_then(|m| m.lookup(q)))
            .or(table);
        if let Some(col) =
            target_table.and_then(|t| t.columns.iter().find(|c| c.name == inf.column))
        {
            inf.resolved_type = Some(apply_array_transform(
                col.sql_type.clone(),
                inf.wrap_as_array,
                inf.unwrap_array_element,
            ));
        }
    }
}

/// Infer column references for `sqlc.slice(...)` occurrences inside `[span_start..span_end]`.
pub(crate) fn infer_slice_params_in_span(
    masked_full: &str,
    span_start: usize,
    span_end: usize,
    indexed_slices: &[(usize, usize, u32, String)],
) -> HashMap<u32, InferredParamCol> {
    let mut result = HashMap::new();
    for (s_start, s_end, idx, slice_name) in indexed_slices {
        if *s_start < span_start || *s_end > span_end {
            continue;
        }
        let prefix = &masked_full[span_start..*s_start];
        if let Some(cap) = SLICE_LHS_RE.captures(prefix) {
            if cap.get(1).is_some() && cap.get(3).is_some() {
                let qualifier = cap.get(2).map(|m| m.as_str().to_lowercase());
                let col = cap[3].to_lowercase();
                result.insert(
                    *idx,
                    InferredParamCol::new_slice(qualifier, col, slice_name.clone()),
                );
            } else if let Some(m) = cap.get(5) {
                let qualifier = cap.get(4).map(|q| q.as_str().to_lowercase());
                let col = m.as_str().to_lowercase();
                result.insert(
                    *idx,
                    InferredParamCol::new_slice(qualifier, col, slice_name.clone()),
                );
            }
        } else {
            result.insert(
                *idx,
                InferredParamCol::new_slice(None, slice_name.clone(), slice_name.clone()),
            );
        }
    }
    result
}

/// Positional placeholder slots (either `?` or `sqlc.slice(...)`) sorted in SQL document order.
pub(crate) struct QmarkAndSlicePositions {
    pub qmark_index_by_pos: HashMap<usize, u32>,
    pub indexed_slices: Vec<(usize, usize, u32, String)>,
    pub all_indices: Vec<u32>,
}

fn collect_qmark_where_matches(
    slice: &str,
    slice_global_start: usize,
    qmark_index_by_pos: &HashMap<usize, u32>,
    result: &mut HashMap<u32, InferredParamCol>,
) {
    let sql_keywords: std::collections::HashSet<&str> = [
        "not", "and", "or", "where", "set", "when", "then", "else", "case", "between", "exists",
        "any", "all", "some", "having",
    ]
    .into_iter()
    .collect();

    for cap in SHARED_QMARK_WHERE_PARAM_RE.captures_iter(slice) {
        let match_end = cap.get(0).unwrap().end();
        let global_q_pos = slice_global_start + match_end - 1;
        if let Some(&idx) = qmark_index_by_pos.get(&global_q_pos) {
            if cap.get(1).is_some() && cap.get(3).is_some() {
                let qualifier = cap.get(2).map(|m| m.as_str().to_lowercase());
                result.insert(idx, InferredParamCol::new(qualifier, cap[3].to_lowercase()));
            } else if let Some(m) = cap.get(5) {
                let word = m.as_str().to_lowercase();
                if !sql_keywords.contains(word.as_str()) {
                    let qualifier = cap.get(4).map(|q| q.as_str().to_lowercase());
                    result.insert(idx, InferredParamCol::new(qualifier, word));
                }
            }
        }
    }
}

pub(crate) fn infer_qmark_param_columns_in_span(
    masked_full: &str,
    span_start: usize,
    span_end: usize,
    positions: &QmarkAndSlicePositions,
) -> HashMap<u32, InferredParamCol> {
    let scope_masked = &masked_full[span_start..span_end];
    let mut result =
        infer_slice_params_in_span(masked_full, span_start, span_end, &positions.indexed_slices);

    if let Some((_, bindings)) = extract_insert_value_bindings(scope_masked) {
        for (col, val_offset, val_expr) in &bindings {
            for (local_pos, ch) in val_expr.char_indices() {
                if ch == '?' {
                    let global_pos = span_start + val_offset + local_pos;
                    if let Some(&idx) = positions.qmark_index_by_pos.get(&global_pos) {
                        result.insert(idx, InferredParamCol::new(None, col.clone()));
                    }
                }
            }
        }

        // Also infer parameters inside ON CONFLICT ... DO UPDATE SET / WHERE
        // and MySQL ON DUPLICATE KEY UPDATE clauses.
        if let Some(upsert) = crate::parser::upsert::parse_upsert(scope_masked) {
            if let Some((w_start, w_clause)) = &upsert.conflict_where {
                collect_qmark_where_matches(
                    w_clause,
                    span_start + *w_start,
                    &positions.qmark_index_by_pos,
                    &mut result,
                );
            }
            for assign in &upsert.assignments {
                collect_qmark_where_matches(
                    &assign.expr,
                    span_start + assign.expr_start,
                    &positions.qmark_index_by_pos,
                    &mut result,
                );
                for (local_pos, ch) in assign.expr.char_indices() {
                    if ch == '?' {
                        let global_pos = span_start + assign.expr_start + local_pos;
                        if let Some(&idx) = positions.qmark_index_by_pos.get(&global_pos) {
                            result.entry(idx).or_insert_with(|| {
                                InferredParamCol::new(None, assign.column.clone())
                            });
                        }
                    }
                }
            }
            if let Some((w_start, w_clause)) = &upsert.update_where {
                collect_qmark_where_matches(
                    w_clause,
                    span_start + *w_start,
                    &positions.qmark_index_by_pos,
                    &mut result,
                );
            }
        }

        return result;
    }

    collect_qmark_where_matches(
        scope_masked,
        span_start,
        &positions.qmark_index_by_pos,
        &mut result,
    );

    // Infer parameters inside `UPDATE ... SET col = COALESCE(?, col)` expressions
    for (col, expr_offset, expr_text) in extract_update_set_assignments(scope_masked) {
        for (local_pos, ch) in expr_text.char_indices() {
            if ch == '?' {
                let global_pos = span_start + expr_offset + local_pos;
                if let Some(&idx) = positions.qmark_index_by_pos.get(&global_pos) {
                    result
                        .entry(idx)
                        .or_insert_with(|| InferredParamCol::new(None, col.clone()));
                }
            }
        }
    }

    // Infer `LIMIT ?` / `OFFSET ?` as integer/bigint when not already inferred
    for m in SHARED_QMARK_LIMIT_OFFSET_RE.find_iter(scope_masked) {
        let global_q_pos = span_start + m.end() - 1;
        if let Some(&idx) = positions.qmark_index_by_pos.get(&global_q_pos) {
            let col_name = if m.as_str().to_ascii_lowercase().starts_with("offset") {
                "offset"
            } else {
                "limit"
            };
            result.entry(idx).or_insert_with(|| {
                InferredParamCol::new_typed(col_name.to_string(), make_bigint_type())
            });
        }
    }

    result
}

pub(crate) fn merge_inferred_params(
    target: &mut HashMap<u32, InferredParamCol>,
    incoming: HashMap<u32, InferredParamCol>,
) {
    for (idx, inf) in incoming {
        match target.get(&idx) {
            Some(existing) if existing.resolved_type.is_some() => {}
            _ => {
                target.insert(idx, inf);
            }
        }
    }
}

/// Split a comma-separated list (CREATE TABLE body, SELECT list, VALUES list),
/// respecting nested parentheses, single-quoted strings, and double-quoted identifiers.
pub(crate) fn split_column_defs(body: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut depth = 0i32;
    let mut in_single_quote = false;
    let mut in_double_quote = false;
    let mut current = String::new();
    let mut chars = body.chars().peekable();

    while let Some(ch) = chars.next() {
        if in_single_quote {
            current.push(ch);
            if ch == '\'' {
                if chars.peek() == Some(&'\'') {
                    current.push(chars.next().unwrap());
                } else {
                    in_single_quote = false;
                }
            }
            continue;
        }
        if in_double_quote {
            current.push(ch);
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    current.push(chars.next().unwrap());
                } else {
                    in_double_quote = false;
                }
            }
            continue;
        }
        match ch {
            '\'' => {
                in_single_quote = true;
                current.push(ch);
            }
            '"' => {
                in_double_quote = true;
                current.push(ch);
            }
            '(' => {
                depth += 1;
                current.push(ch);
            }
            ')' => {
                depth -= 1;
                current.push(ch);
            }
            ',' if depth == 0 => {
                let trimmed = current.trim().to_string();
                if !trimmed.is_empty() {
                    parts.push(trimmed);
                }
                current.clear();
            }
            _ => current.push(ch),
        }
    }
    let trimmed = current.trim().to_string();
    if !trimmed.is_empty() {
        parts.push(trimmed);
    }
    parts
}

pub(crate) struct QueryBlock {
    pub name: String,
    pub command: QueryCommand,
    pub sql: String,
    pub comments: String,
}

pub(crate) fn split_query_blocks(sql: &str) -> Vec<QueryBlock> {
    let header_re = &*QUERY_HEADER_RE;

    let lines: Vec<&str> = sql.lines().collect();
    let mut blocks: Vec<QueryBlock> = Vec::new();
    let mut current: Option<QueryBlock> = None;
    let mut comment_buffer = String::new();

    for line in &lines {
        let trimmed = line.trim();

        if let Some(cap) = header_re.captures(trimmed) {
            if let Some(block) = current.take() {
                blocks.push(block);
            }

            let command = match &cap[2] {
                "one" => QueryCommand::One,
                "many" => QueryCommand::Many,
                "execresult" => QueryCommand::ExecResult,
                "batchexec" => QueryCommand::BatchExec,
                _ => QueryCommand::Exec,
            };

            let mut comments = comment_buffer.clone();
            comments.push_str(trimmed);
            comments.push('\n');
            comment_buffer.clear();

            current = Some(QueryBlock {
                name: cap[1].to_string(),
                command,
                sql: String::new(),
                comments,
            });
        } else if trimmed.starts_with("--") {
            if let Some(ref mut block) = current {
                block.comments.push_str(trimmed);
                block.comments.push('\n');
            } else {
                comment_buffer.push_str(trimmed);
                comment_buffer.push('\n');
            }
        } else if let Some(ref mut block) = current
            && !trimmed.is_empty()
        {
            if !block.sql.is_empty() {
                block.sql.push(' ');
            }
            block.sql.push_str(trimmed);
        }
    }

    if let Some(block) = current {
        blocks.push(block);
    }

    blocks
}

pub(crate) fn build_params(
    comments: &str,
    table: Option<&TableDef>,
    alias_map: Option<&AliasMap<'_>>,
    param_indices: Vec<u32>,
    inferred_cols: HashMap<u32, InferredParamCol>,
) -> Vec<ParamDef> {
    if param_indices.is_empty() {
        return Vec::new();
    }

    let (_, ann) = extract_annotations(comments);

    let raw_params: Vec<RawParam> = param_indices
        .iter()
        .map(|&idx| RawParam {
            index: idx,
            column: inferred_cols.get(&idx).map(|c| c.column.clone()),
            r#override: ann.param_overrides.get(&idx).cloned().or_else(|| {
                inferred_cols
                    .get(&idx)
                    .and_then(|c| c.explicit_name.clone())
            }),
        })
        .collect();

    let names = resolve_param_names(&raw_params);

    param_indices
        .iter()
        .enumerate()
        .map(|(i, &idx)| {
            let inferred = inferred_cols.get(&idx);
            let sql_type = if let Some(inf) = inferred {
                if let Some(resolved) = &inf.resolved_type {
                    resolved.clone()
                } else {
                    let target_table = inf
                        .qualifier
                        .as_deref()
                        .and_then(|q| alias_map.and_then(|m| m.lookup(q)))
                        .or(table);
                    let base = target_table
                        .and_then(|tbl| tbl.columns.iter().find(|c| c.name == inf.column))
                        .map(|c| c.sql_type.clone())
                        .unwrap_or_else(make_unknown_type);
                    apply_array_transform(base, inf.wrap_as_array, inf.unwrap_array_element)
                }
            } else {
                make_unknown_type()
            };

            ParamDef {
                index: idx,
                name: names[i].clone(),
                sql_type,
                is_slice: inferred.is_some_and(|inf| inf.is_slice),
                nullable: inferred.is_some_and(|inf| inf.nullable),
            }
        })
        .collect()
}

pub(crate) fn apply_column_annotations(col: &mut ColumnDef, comment: &str, col_line: &str) {
    let combined = format!("{comment}\n{col_line}");
    let (_, ann) = extract_annotations(&combined);
    if let Some(values) = ann.enums.get(&col.name) {
        col.sql_type.category = SqlTypeCategory::Enum;
        col.sql_type.enum_values = Some(values.clone());
    }
    if let Some(shape) = ann.json_shapes.get(&col.name) {
        col.sql_type.json_shape = Some(shape.clone());
    }
}

pub(crate) fn make_unknown_column(name: &str) -> ColumnDef {
    ColumnDef {
        name: name.to_string(),
        alias: None,
        source_table: None,
        sql_type: SqlType {
            raw: "unknown".to_string(),
            normalized: "unknown".to_string(),
            category: SqlTypeCategory::Unknown,
            element_type: None,
            enum_name: None,
            enum_values: None,
            json_shape: None,
        },
        nullable: true,
        has_default: false,
    }
}

pub(crate) fn make_unknown_type() -> SqlType {
    SqlType {
        raw: "unknown".to_string(),
        normalized: "unknown".to_string(),
        category: SqlTypeCategory::Unknown,
        element_type: None,
        enum_name: None,
        enum_values: None,
        json_shape: None,
    }
}
