//! SQL expression, aggregate, window-function, and scalar-subquery return-type
//! inference with nullability tracking.
//!
//! Supports:
//! - Aggregates: `COUNT`, `SUM`, `AVG`, `MIN`, `MAX`
//! - Window functions: `ROW_NUMBER`, `RANK`, `DENSE_RANK`, `NTILE`, `CUME_DIST`,
//!   `PERCENT_RANK`, `LAG`, `LEAD`, `FIRST_VALUE`, `LAST_VALUE`, `NTH_VALUE`,
//!   plus windowed aggregates (`COUNT/SUM/AVG/MIN/MAX ... OVER (...)`)
//! - Scalar subqueries: `(SELECT ...)` (including correlated, CTE, and compound)
//! - Null handling: `COALESCE`, `IFNULL`, `NULLIF`
//! - Explicit casts: `CAST(expr AS type)` and Postgres `expr::type`
//! - Predicates: `EXISTS (...)` and `NOT EXISTS (...)`
//! - Conditional expressions: `CASE [expr] WHEN ... THEN ... [ELSE ...] END`
//! - Literals (`NULL`, booleans, strings, integers, floats) and nested compositions
//!
//! Dialect-aware across Postgres, MySQL, and SQLite.

use std::collections::HashSet;
use std::sync::LazyLock;

use regex::Regex;

use crate::error::{Result, SqlcxError};
use crate::ir::{ColumnDef, EnumDef, SqlType, SqlTypeCategory, TableDef};
use crate::parser::compound::{is_compound_query, resolve_compound_select_columns};
use crate::parser::cte::resolve_cte_context_for_dialect;
use crate::parser::joins::{
    AliasEntry, AliasMap, extract_outer_from_body, extract_select_cols_part, split_as_alias,
};
use crate::parser::{
    find_from_table_in_sql, mask_sql_string_literals, split_column_defs, strip_ident_quotes,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SqlDialect {
    Postgres,
    MySql,
    Sqlite,
}

pub struct ExprContext<'a> {
    pub dialect: SqlDialect,
    pub table: Option<&'a TableDef>,
    pub alias_map: Option<&'a AliasMap<'a>>,
    pub schema_tables: &'a [TableDef],
    pub enums: &'a [EnumDef],
    pub source_file: &'a str,
    pub is_multi_table: bool,
}

#[derive(Debug, Clone)]
pub struct InferredExpr {
    pub name: String,
    pub sql_type: SqlType,
    pub nullable: bool,
    pub source_table: Option<String>,
    pub has_default: bool,
    pub is_null_literal: bool,
}

static MULTI_WORD_TZ_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(timestamp|time)(?:\s*\([^)]*\))?\s+(with(?:out)?)\s+time\s+zone(\[\])?$")
        .unwrap()
});

static CAST_BASE_TYPE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)^(?:(?:[`"\[]?[A-Za-z_][A-Za-z0-9_]*[`"\]]?)\.)?([`"\[]?[A-Za-z_][A-Za-z0-9_]*[`"\]]?)(?:\s*\([^)]*\))?$"#).unwrap()
});

static TINYINT_ONE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^tinyint\s*\(\s*1\s*\)$").unwrap());

static EXISTS_PREFIX_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:NOT\s+)?EXISTS\s*\(").unwrap());

static CAST_PREFIX_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^CAST\s*\(").unwrap());

static FUNC_CALL_HEAD_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([A-Za-z_][A-Za-z0-9_]*)\s*\(").unwrap());

static DISTINCT_OR_ALL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:DISTINCT|ALL)\s+").unwrap());

static NULLS_TREATMENT_SUFFIX_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)\s+(IGNORE|RESPECT)\s+NULLS\s*$").unwrap());

static FILTER_SUFFIX_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)\s+FILTER\s*\(").unwrap());

fn make_sql_type(raw: &str, normalized: &str, category: SqlTypeCategory) -> SqlType {
    SqlType {
        raw: raw.to_string(),
        normalized: normalized.to_string(),
        category,
        element_type: None,
        enum_name: None,
        enum_values: None,
        json_shape: None,
    }
}

pub(crate) fn bigint_type() -> SqlType {
    make_sql_type("bigint", "bigint", SqlTypeCategory::Number)
}

pub(crate) fn integer_type() -> SqlType {
    make_sql_type("integer", "integer", SqlTypeCategory::Number)
}

pub(crate) fn double_type() -> SqlType {
    make_sql_type(
        "double precision",
        "double precision",
        SqlTypeCategory::Number,
    )
}

pub(crate) fn boolean_type() -> SqlType {
    make_sql_type("boolean", "boolean", SqlTypeCategory::Boolean)
}

pub(crate) fn text_type() -> SqlType {
    make_sql_type("text", "text", SqlTypeCategory::String)
}

fn unknown_type() -> SqlType {
    make_sql_type("unknown", "unknown", SqlTypeCategory::Unknown)
}

pub(crate) fn is_float_or_decimal_type(sql_type: &SqlType) -> bool {
    let upper = sql_type.raw.to_uppercase();
    let norm = sql_type.normalized.to_lowercase();
    upper.contains("REAL")
        || upper.contains("FLOAT")
        || upper.contains("DOUBLE")
        || upper.contains("DECIMAL")
        || upper.contains("NUMERIC")
        || matches!(
            norm.as_str(),
            "real"
                | "float"
                | "float4"
                | "float8"
                | "double"
                | "double precision"
                | "decimal"
                | "numeric"
        )
}

pub(crate) fn is_bigint_type(sql_type: &SqlType) -> bool {
    let upper = sql_type.raw.to_uppercase();
    let norm = sql_type.normalized.to_lowercase();
    upper.contains("BIGINT")
        || upper.contains("BIGSERIAL")
        || matches!(norm.as_str(), "bigint" | "bigserial" | "int8")
}

/// Unify two SQL types from branches (COALESCE, CASE WHEN, UNION/INTERSECT/EXCEPT).
/// Returns `None` when two concrete non-unknown categories are incompatible.
pub(crate) fn unify_sql_types(a: &SqlType, b: &SqlType) -> Option<SqlType> {
    if a.category == SqlTypeCategory::Unknown {
        return Some(b.clone());
    }
    if b.category == SqlTypeCategory::Unknown {
        return Some(a.clone());
    }

    if a.element_type.is_some() || b.element_type.is_some() {
        match (&a.element_type, &b.element_type) {
            (Some(ea), Some(eb)) => {
                let unified_elem = unify_sql_types(ea, eb)?;
                return Some(SqlType {
                    raw: format!("{}[]", unified_elem.raw),
                    normalized: format!("{}[]", unified_elem.normalized),
                    category: unified_elem.category.clone(),
                    element_type: Some(Box::new(unified_elem)),
                    enum_name: None,
                    enum_values: None,
                    json_shape: None,
                });
            }
            _ => return None,
        }
    }

    match (&a.category, &b.category) {
        (SqlTypeCategory::Number, SqlTypeCategory::Number) => {
            if is_float_or_decimal_type(a) || is_float_or_decimal_type(b) {
                if (a.normalized == "numeric" && b.normalized == "numeric")
                    || (a.normalized == "decimal" && b.normalized == "decimal")
                {
                    Some(a.clone())
                } else {
                    Some(double_type())
                }
            } else if is_bigint_type(a) || is_bigint_type(b) {
                Some(bigint_type())
            } else {
                Some(a.clone())
            }
        }
        (SqlTypeCategory::Enum, SqlTypeCategory::Enum) => {
            if (a.enum_name.is_some() && a.enum_name == b.enum_name)
                || (a.enum_values.is_some() && a.enum_values == b.enum_values)
            {
                Some(a.clone())
            } else {
                Some(text_type())
            }
        }
        (SqlTypeCategory::Enum, SqlTypeCategory::String)
        | (SqlTypeCategory::String, SqlTypeCategory::Enum) => Some(text_type()),
        (ca, cb) if ca == cb => Some(a.clone()),
        _ => None,
    }
}

/// Resolve a SQL type specification (from `CAST(expr AS type)` or `expr::type`)
/// into a `SqlType` using dialect-aware mapping and schema enums.
pub fn resolve_cast_sql_type(raw_type: &str, dialect: SqlDialect, enums: &[EnumDef]) -> SqlType {
    let trimmed = raw_type.trim();
    if let Some(base_raw) = trimmed.strip_suffix("[]") {
        let elem = resolve_cast_sql_type(base_raw, dialect, enums);
        return SqlType {
            raw: format!("{}[]", elem.raw),
            normalized: format!("{}[]", elem.normalized),
            category: elem.category.clone(),
            element_type: Some(Box::new(elem)),
            enum_name: None,
            enum_values: None,
            json_shape: None,
        };
    }

    let collapsed = collapse_spaces(trimmed);
    let lower = collapsed.to_lowercase();

    // Multi-word timezone types
    if let Some(cap) = MULTI_WORD_TZ_RE.captures(&collapsed) {
        let base = cap[1].to_lowercase();
        let tz = cap[2].to_lowercase();
        let norm = format!("{base} {tz} time zone");
        return make_sql_type(&norm, &norm, SqlTypeCategory::Date);
    }

    // Multi-word standard SQL types
    if lower == "double precision" {
        return double_type();
    }
    if lower.starts_with("character varying") {
        return make_sql_type(
            "character varying",
            "character varying",
            SqlTypeCategory::String,
        );
    }
    if lower == "signed"
        || lower == "signed int"
        || lower == "signed integer"
        || lower == "unsigned"
        || lower == "unsigned int"
        || lower == "unsigned integer"
    {
        return bigint_type();
    }

    if dialect == SqlDialect::MySql && TINYINT_ONE_RE.is_match(&collapsed) {
        return make_sql_type("tinyint(1)", "tinyint(1)", SqlTypeCategory::Boolean);
    }

    // Strip optional schema prefix, quotes, and parenthesized length/precision
    let base_name = if let Some(cap) = CAST_BASE_TYPE_RE.captures(&collapsed) {
        strip_ident_quotes(&cap[1]).to_lowercase()
    } else {
        strip_ident_quotes(&lower).to_lowercase()
    };

    // Normalize Postgres shorthand aliases that affect integer/float width in codegen
    if dialect == SqlDialect::Postgres {
        match base_name.as_str() {
            "int8" => return bigint_type(),
            "int4" | "int2" => return integer_type(),
            "float8" | "float4" => return double_type(),
            _ => {}
        }
    }

    // Check schema enums
    if let Some(enum_def) = enums
        .iter()
        .find(|e| e.name.eq_ignore_ascii_case(&base_name))
    {
        return SqlType {
            raw: enum_def.name.clone(),
            normalized: enum_def.name.clone(),
            category: SqlTypeCategory::Enum,
            element_type: None,
            enum_name: Some(enum_def.name.clone()),
            enum_values: None,
            json_shape: None,
        };
    }

    let category = match dialect {
        SqlDialect::Postgres => match base_name.as_str() {
            "text" | "varchar" | "char" | "character" | "name" | "bpchar" => {
                SqlTypeCategory::String
            }
            "integer" | "int" | "smallint" | "bigint" | "smallserial" | "serial" | "bigserial"
            | "real" | "numeric" | "decimal" | "float" | "double" => SqlTypeCategory::Number,
            "boolean" | "bool" => SqlTypeCategory::Boolean,
            "timestamp" | "timestamptz" | "date" | "time" | "timetz" => SqlTypeCategory::Date,
            "json" | "jsonb" => SqlTypeCategory::Json,
            "uuid" => SqlTypeCategory::Uuid,
            "bytea" => SqlTypeCategory::Binary,
            _ => SqlTypeCategory::Unknown,
        },
        SqlDialect::MySql => match base_name.as_str() {
            "text" | "varchar" | "char" | "nchar" | "character" | "tinytext" | "mediumtext"
            | "longtext" => SqlTypeCategory::String,
            "int" | "integer" | "tinyint" | "smallint" | "mediumint" | "bigint" | "serial"
            | "float" | "double" | "real" | "decimal" | "numeric" => SqlTypeCategory::Number,
            "boolean" | "bool" => SqlTypeCategory::Boolean,
            "date" | "datetime" | "timestamp" | "time" | "year" => SqlTypeCategory::Date,
            "json" => SqlTypeCategory::Json,
            "binary" | "varbinary" | "blob" | "tinyblob" | "mediumblob" | "longblob" => {
                SqlTypeCategory::Binary
            }
            _ => SqlTypeCategory::Unknown,
        },
        SqlDialect::Sqlite => match base_name.as_str() {
            "integer" | "int" | "tinyint" | "smallint" | "mediumint" | "bigint" | "real"
            | "double" | "float" | "decimal" | "numeric" => SqlTypeCategory::Number,
            "text" | "varchar" | "char" | "character" | "clob" | "nchar" | "nvarchar" => {
                SqlTypeCategory::String
            }
            "blob" => SqlTypeCategory::Binary,
            "boolean" | "bool" => SqlTypeCategory::Boolean,
            "datetime" | "timestamp" | "date" | "time" => SqlTypeCategory::Date,
            "json" => SqlTypeCategory::Json,
            _ => SqlTypeCategory::Unknown,
        },
    };

    make_sql_type(&base_name, &base_name, category)
}

fn collapse_spaces(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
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

fn unwrap_outer_parens(expr: &str) -> &str {
    let mut current = expr.trim();
    loop {
        if !current.starts_with('(') || !current.ends_with(')') {
            return current;
        }
        let masked = mask_sql_string_literals(current);
        if find_matching_paren(&masked, 0) == Some(current.len() - 1) {
            current = current[1..current.len() - 1].trim();
        } else {
            return current;
        }
    }
}

fn is_valid_type_spec(rhs: &str) -> bool {
    let trimmed = rhs.trim();
    if trimmed.is_empty() {
        return false;
    }
    let without_arr = trimmed.strip_suffix("[]").unwrap_or(trimmed).trim();
    if without_arr.is_empty() {
        return false;
    }
    let collapsed = collapse_spaces(without_arr);
    let lower = collapsed.to_lowercase();
    if MULTI_WORD_TZ_RE.is_match(&collapsed)
        || lower == "double precision"
        || lower.starts_with("character varying")
        || matches!(
            lower.as_str(),
            "signed"
                | "signed int"
                | "signed integer"
                | "unsigned"
                | "unsigned int"
                | "unsigned integer"
        )
    {
        return true;
    }
    CAST_BASE_TYPE_RE.is_match(&collapsed)
}

/// Find the rightmost top-level `::` cast separator whose RHS is a valid SQL type spec.
fn split_pg_cast(expr: &str) -> Option<(&str, &str)> {
    let masked = mask_sql_string_literals(expr);
    let bytes = masked.as_bytes();
    let mut depth = 0i32;
    let mut candidate_positions = Vec::new();
    let mut i = 0;
    while i + 1 < bytes.len() {
        match bytes[i] {
            b'(' => depth += 1,
            b')' => depth = (depth - 1).max(0),
            b':' if depth == 0 && bytes[i + 1] == b':' => {
                candidate_positions.push(i);
                i += 2;
                continue;
            }
            _ => {}
        }
        i += 1;
    }

    for pos in candidate_positions.into_iter().rev() {
        let lhs = expr[..pos].trim();
        let rhs = expr[pos + 2..].trim();
        if !lhs.is_empty() && is_valid_type_spec(rhs) {
            return Some((lhs, rhs));
        }
    }
    None
}

fn is_case_expr(expr: &str) -> bool {
    let masked = mask_sql_string_literals(expr);
    let bytes = masked.as_bytes();
    if !keyword_at(bytes, 0, b"CASE") {
        return false;
    }
    if bytes.len() < 7 || !keyword_at(bytes, bytes.len() - 3, b"END") {
        return false;
    }
    // Verify the initial CASE matches the final END at depth 0.
    let mut paren_depth = 0i32;
    let mut case_depth = 0i32;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'(' => paren_depth += 1,
            b')' => paren_depth = (paren_depth - 1).max(0),
            _ if paren_depth == 0 && keyword_at(bytes, i, b"CASE") => {
                case_depth += 1;
                i += 4;
                continue;
            }
            _ if paren_depth == 0 && keyword_at(bytes, i, b"END") => {
                case_depth -= 1;
                if case_depth == 0 {
                    return i + 3 == bytes.len();
                }
                i += 3;
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    false
}

/// Extract the `THEN` branch expressions and optional `ELSE` expression from a `CASE ... END`.
fn parse_case_branches(expr: &str) -> Option<(Vec<&str>, Option<&str>)> {
    if !is_case_expr(expr) {
        return None;
    }
    let inner = &expr[4..expr.len() - 3];
    let masked = mask_sql_string_literals(inner);
    let bytes = masked.as_bytes();

    #[derive(Clone, Copy)]
    enum MarkerKind {
        When,
        Then,
        Else,
    }

    let mut markers: Vec<(usize, usize, MarkerKind)> = Vec::new();
    let mut paren_depth = 0i32;
    let mut nested_case = 0i32;
    let mut i = 0;

    while i < bytes.len() {
        match bytes[i] {
            b'(' => paren_depth += 1,
            b')' => paren_depth = (paren_depth - 1).max(0),
            _ if paren_depth == 0 && keyword_at(bytes, i, b"CASE") => {
                nested_case += 1;
                i += 4;
                continue;
            }
            _ if paren_depth == 0 && keyword_at(bytes, i, b"END") => {
                nested_case = (nested_case - 1).max(0);
                i += 3;
                continue;
            }
            _ if paren_depth == 0 && nested_case == 0 && keyword_at(bytes, i, b"WHEN") => {
                markers.push((i, i + 4, MarkerKind::When));
                i += 4;
                continue;
            }
            _ if paren_depth == 0 && nested_case == 0 && keyword_at(bytes, i, b"THEN") => {
                markers.push((i, i + 4, MarkerKind::Then));
                i += 4;
                continue;
            }
            _ if paren_depth == 0 && nested_case == 0 && keyword_at(bytes, i, b"ELSE") => {
                markers.push((i, i + 4, MarkerKind::Else));
                i += 4;
                continue;
            }
            _ => {}
        }
        i += 1;
    }

    let mut then_exprs = Vec::new();
    let mut else_expr = None;

    for (idx, &(_, end_pos, kind)) in markers.iter().enumerate() {
        let next_start = markers.get(idx + 1).map(|m| m.0).unwrap_or(inner.len());
        match kind {
            MarkerKind::Then => {
                let slice = inner[end_pos..next_start].trim();
                if !slice.is_empty() {
                    then_exprs.push(slice);
                }
            }
            MarkerKind::Else => {
                let slice = inner[end_pos..next_start].trim();
                if !slice.is_empty() {
                    else_expr = Some(slice);
                }
            }
            MarkerKind::When => {}
        }
    }

    if then_exprs.is_empty() {
        return None;
    }

    Some((then_exprs, else_expr))
}

fn is_single_string_literal(expr: &str) -> bool {
    let bytes = expr.as_bytes();
    if bytes.len() < 2 || bytes[0] != b'\'' || bytes[bytes.len() - 1] != b'\'' {
        return false;
    }
    let mut i = 1;
    while i < bytes.len() - 1 {
        if bytes[i] == b'\'' {
            if i + 1 < bytes.len() - 1 && bytes[i + 1] == b'\'' {
                i += 2;
                continue;
            }
            return false;
        }
        i += 1;
    }
    true
}

fn parse_literal(expr: &str) -> Option<InferredExpr> {
    let trimmed = expr.trim();
    if trimmed.eq_ignore_ascii_case("NULL") {
        return Some(InferredExpr {
            name: "null".to_string(),
            sql_type: unknown_type(),
            nullable: true,
            source_table: None,
            has_default: false,
            is_null_literal: true,
        });
    }
    if trimmed.eq_ignore_ascii_case("TRUE") || trimmed.eq_ignore_ascii_case("FALSE") {
        return Some(InferredExpr {
            name: "bool".to_string(),
            sql_type: boolean_type(),
            nullable: false,
            source_table: None,
            has_default: false,
            is_null_literal: false,
        });
    }
    if is_single_string_literal(trimmed) {
        return Some(InferredExpr {
            name: "literal".to_string(),
            sql_type: text_type(),
            nullable: false,
            source_table: None,
            has_default: false,
            is_null_literal: false,
        });
    }

    let numeric = trimmed
        .strip_prefix('+')
        .or_else(|| trimmed.strip_prefix('-'))
        .unwrap_or(trimmed);
    if !numeric.is_empty() && numeric.bytes().all(|b| b.is_ascii_digit()) {
        return Some(InferredExpr {
            name: "literal".to_string(),
            sql_type: integer_type(),
            nullable: false,
            source_table: None,
            has_default: false,
            is_null_literal: false,
        });
    }
    if let Some((int_part, frac_part)) = numeric.split_once('.')
        && (!int_part.is_empty() || !frac_part.is_empty())
        && int_part.bytes().all(|b| b.is_ascii_digit())
        && frac_part.bytes().all(|b| b.is_ascii_digit())
    {
        return Some(InferredExpr {
            name: "literal".to_string(),
            sql_type: double_type(),
            nullable: false,
            source_table: None,
            has_default: false,
            is_null_literal: false,
        });
    }

    None
}

fn is_valid_ident_part(s: &str) -> bool {
    let clean = strip_ident_quotes(s);
    !clean.is_empty() && clean.chars().all(|c| c.is_alphanumeric() || c == '_')
}

fn resolve_column_ref(expr: &str, ctx: &ExprContext<'_>) -> Result<Option<InferredExpr>> {
    let trimmed = expr.trim();
    if trimmed.contains('(') || trimmed.contains(')') || trimmed.contains(' ') {
        return Ok(None);
    }

    // Qualified column reference: `qualifier.column`
    if let Some((qual_raw, col_raw)) = trimmed.split_once('.') {
        if col_raw.contains('.') || !is_valid_ident_part(qual_raw) || !is_valid_ident_part(col_raw)
        {
            return Ok(None);
        }
        let qualifier = strip_ident_quotes(qual_raw);
        let col_name = strip_ident_quotes(col_raw);
        let Some(map) = ctx.alias_map else {
            return Err(SqlcxError::ParseError {
                file: ctx.source_file.to_string(),
                message: format!(
                    "unknown table qualifier `{qualifier}` in expression `{trimmed}` (not in FROM/JOIN clause)"
                ),
            });
        };
        let entry = map
            .lookup_entry(qualifier)
            .ok_or_else(|| SqlcxError::ParseError {
                file: ctx.source_file.to_string(),
                message: format!(
                    "unknown table qualifier `{qualifier}` in expression `{trimmed}` (not in FROM/JOIN clause)"
                ),
            })?;
        let column = entry
            .table
            .columns
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(col_name))
            .ok_or_else(|| SqlcxError::ParseError {
                file: ctx.source_file.to_string(),
                message: format!(
                    "column `{col_name}` not found on table `{}`",
                    entry.table.name
                ),
            })?;

        return Ok(Some(InferredExpr {
            name: column.name.clone(),
            sql_type: column.sql_type.clone(),
            nullable: column.nullable || entry.nullable,
            source_table: Some(entry.table.name.clone()),
            has_default: column.has_default,
            is_null_literal: false,
        }));
    }

    // Unqualified column reference
    if !is_valid_ident_part(trimmed) {
        return Ok(None);
    }
    let col_name = strip_ident_quotes(trimmed).to_lowercase();

    if ctx.is_multi_table {
        if let Some(map) = ctx.alias_map {
            let matches = find_unqualified_matches_in_alias_map(map, &col_name);
            if matches.len() == 1 {
                let (entry, column) = matches[0];
                return Ok(Some(InferredExpr {
                    name: column.name.clone(),
                    sql_type: column.sql_type.clone(),
                    nullable: column.nullable || entry.nullable,
                    source_table: Some(entry.table.name.clone()),
                    has_default: column.has_default,
                    is_null_literal: false,
                }));
            }
            if matches.len() > 1 {
                let mut table_names: Vec<String> =
                    matches.iter().map(|(e, _)| e.table.name.clone()).collect();
                table_names.sort();
                table_names.dedup();
                return Err(SqlcxError::ParseError {
                    file: ctx.source_file.to_string(),
                    message: format!(
                        "column `{col_name}` is ambiguous across joined tables {}; qualify it explicitly (e.g. `{}.{col_name}`)",
                        table_names.join(", "),
                        table_names[0]
                    ),
                });
            }
        }
        return Ok(None);
    }

    if let Some(tbl) = ctx.table
        && let Some(col) = tbl
            .columns
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(&col_name))
    {
        return Ok(Some(InferredExpr {
            name: col.name.clone(),
            sql_type: col.sql_type.clone(),
            nullable: col.nullable,
            source_table: None,
            has_default: col.has_default,
            is_null_literal: false,
        }));
    }

    Ok(None)
}

fn find_unqualified_matches_in_alias_map<'a>(
    map: &'a AliasMap<'a>,
    col_name: &str,
) -> Vec<(AliasEntry<'a>, &'a ColumnDef)> {
    let mut seen_tables: HashSet<*const TableDef> = HashSet::new();
    let mut matches = Vec::new();
    for entry in map.entries() {
        let ptr = entry.table as *const TableDef;
        if !seen_tables.insert(ptr) {
            continue;
        }
        if let Some(col) = entry
            .table
            .columns
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(col_name))
        {
            matches.push((entry, col));
        }
    }
    matches
}

fn find_outer_cast_as(inner: &str) -> Option<(&str, &str)> {
    let masked = mask_sql_string_literals(inner);
    let bytes = masked.as_bytes();
    let mut depth = 0i32;
    let mut last_as = None;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'(' => depth += 1,
            b')' => depth = (depth - 1).max(0),
            _ if depth == 0 && keyword_at(bytes, i, b"AS") => {
                last_as = Some(i);
                i += 2;
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    let pos = last_as?;
    let lhs = inner[..pos].trim();
    let rhs = inner[pos + 2..].trim();
    if lhs.is_empty() || rhs.is_empty() {
        return None;
    }
    Some((lhs, rhs))
}

fn unify_branch_inferred(branches: &[InferredExpr]) -> SqlType {
    let mut acc: Option<SqlType> = None;
    for b in branches {
        if b.is_null_literal || b.sql_type.category == SqlTypeCategory::Unknown {
            continue;
        }
        acc = match acc {
            None => Some(b.sql_type.clone()),
            Some(prev) => Some(unify_sql_types(&prev, &b.sql_type).unwrap_or(prev)),
        };
    }
    acc.unwrap_or_else(unknown_type)
}

fn has_top_level_keyword(masked: &str, kw: &[u8]) -> bool {
    let bytes = masked.as_bytes();
    let mut depth = 0i32;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'(' => depth += 1,
            b')' => depth = (depth - 1).max(0),
            _ if depth == 0 && keyword_at(bytes, i, kw) => return true,
            _ => {}
        }
        i += 1;
    }
    false
}

/// Parse a window-function call of the form:
/// `<func>(<args>) [IGNORE|RESPECT NULLS] [FILTER (WHERE ...)] OVER (<spec> | <window_name>)`
/// Returns `(func_name_lowercase, args_body, ignore_nulls)`.
fn parse_window_call(expr: &str) -> Option<(String, &str, bool)> {
    let masked = mask_sql_string_literals(expr);
    let bytes = masked.as_bytes();
    let mut depth = 0i32;
    let mut over_pos = None;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'(' => depth += 1,
            b')' => depth = (depth - 1).max(0),
            _ if depth == 0 && keyword_at(bytes, i, b"OVER") => {
                over_pos = Some(i);
                i += 4;
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    let over_idx = over_pos?;
    let mut after_over = over_idx + 4;
    while after_over < bytes.len() && bytes[after_over].is_ascii_whitespace() {
        after_over += 1;
    }
    if after_over >= bytes.len() {
        return None;
    }

    // Validate the window specification after OVER: either `(...)` or a window name.
    if bytes[after_over] == b'(' {
        if find_matching_paren(&masked, after_over) != Some(bytes.len() - 1) {
            return None;
        }
    } else {
        let win_name = expr[after_over..].trim();
        if !is_valid_ident_part(win_name) {
            return None;
        }
    }

    let mut lhs = expr[..over_idx].trim_end();

    // Strip optional `FILTER (WHERE ...)` suffix before OVER.
    let lhs_masked = mask_sql_string_literals(lhs);
    if let Some(m) = FILTER_SUFFIX_RE.find(&lhs_masked) {
        let filter_open = m.end() - 1;
        if find_matching_paren(&lhs_masked, filter_open) == Some(lhs.len() - 1) {
            lhs = lhs[..m.start()].trim_end();
        }
    }

    // Strip optional trailing `IGNORE NULLS` / `RESPECT NULLS` outside parens.
    let mut ignore_nulls = false;
    if let Some(cap) = NULLS_TREATMENT_SUFFIX_RE.captures(lhs) {
        ignore_nulls = cap[1].eq_ignore_ascii_case("IGNORE");
        lhs = lhs[..cap.get(0).unwrap().start()].trim_end();
    }

    // Match `<func_name>(<args>)` covering the entire remaining LHS.
    let cap = FUNC_CALL_HEAD_RE.captures(lhs)?;
    let open_pos = cap.get(0).unwrap().end() - 1;
    let call_masked = mask_sql_string_literals(lhs);
    if find_matching_paren(&call_masked, open_pos) != Some(lhs.len() - 1) {
        return None;
    }
    let func_name = cap[1].to_lowercase();
    let args_body = lhs[open_pos + 1..lhs.len() - 1].trim();
    Some((func_name, args_body, ignore_nulls))
}

/// Strip optional trailing `IGNORE NULLS` / `RESPECT NULLS` inside a window
/// function argument (e.g. `FIRST_VALUE(bio IGNORE NULLS)`).
fn strip_nulls_treatment(arg: &str) -> (&str, bool) {
    if let Some(cap) = NULLS_TREATMENT_SUFFIX_RE.captures(arg) {
        let is_ignore = cap[1].eq_ignore_ascii_case("IGNORE");
        (arg[..cap.get(0).unwrap().start()].trim(), is_ignore)
    } else {
        (arg.trim(), false)
    }
}

fn infer_window_function(
    func_name: &str,
    args_body: &str,
    outer_ignore_nulls: bool,
    ctx: &ExprContext<'_>,
) -> Result<Option<InferredExpr>> {
    match func_name {
        "row_number" | "rank" | "dense_rank" => Ok(Some(InferredExpr {
            name: func_name.to_string(),
            sql_type: bigint_type(),
            nullable: false,
            source_table: None,
            has_default: false,
            is_null_literal: false,
        })),
        "ntile" => Ok(Some(InferredExpr {
            name: "ntile".to_string(),
            sql_type: integer_type(),
            nullable: false,
            source_table: None,
            has_default: false,
            is_null_literal: false,
        })),
        "cume_dist" | "percent_rank" => Ok(Some(InferredExpr {
            name: func_name.to_string(),
            sql_type: double_type(),
            nullable: false,
            source_table: None,
            has_default: false,
            is_null_literal: false,
        })),
        "lag" | "lead" => {
            let args = split_column_defs(args_body);
            if args.is_empty() || args.len() > 3 {
                return Ok(None);
            }
            let (first_arg, _) = strip_nulls_treatment(&args[0]);
            let first_inf = infer_expression(first_arg, ctx)?;

            let (sql_type, nullable) = if let Some(default_arg) = args.get(2) {
                let default_inf = infer_expression(default_arg, ctx)?;
                let unified_type = match (&first_inf, &default_inf) {
                    (Some(a), Some(b)) => unify_branch_inferred(&[a.clone(), b.clone()]),
                    (Some(a), None) => a.sql_type.clone(),
                    (None, Some(b)) => b.sql_type.clone(),
                    (None, None) => unknown_type(),
                };
                // Even with a non-null default fallback, LAG/LEAD can still return NULL
                // when the target row's own expression evaluates to NULL.
                let first_nullable = first_inf.as_ref().is_none_or(|i| i.nullable);
                let default_nullable = default_inf.as_ref().is_none_or(|i| i.nullable);
                (unified_type, first_nullable || default_nullable)
            } else {
                let ty = first_inf.map(|i| i.sql_type).unwrap_or_else(unknown_type);
                (ty, true)
            };

            Ok(Some(InferredExpr {
                name: func_name.to_string(),
                sql_type,
                nullable,
                source_table: None,
                has_default: false,
                is_null_literal: false,
            }))
        }
        "first_value" | "last_value" => {
            let args = split_column_defs(args_body);
            if args.len() != 1 {
                return Ok(None);
            }
            let (arg_expr, inner_ignore_nulls) = strip_nulls_treatment(&args[0]);
            let inner = infer_expression(arg_expr, ctx)?;
            let ignore_nulls = outer_ignore_nulls || inner_ignore_nulls;
            let nullable = ignore_nulls || inner.as_ref().is_none_or(|i| i.nullable);
            let sql_type = inner.map(|i| i.sql_type).unwrap_or_else(unknown_type);
            Ok(Some(InferredExpr {
                name: func_name.to_string(),
                sql_type,
                nullable,
                source_table: None,
                has_default: false,
                is_null_literal: false,
            }))
        }
        "nth_value" => {
            let args = split_column_defs(args_body);
            if args.len() != 2 {
                return Ok(None);
            }
            let (arg_expr, _) = strip_nulls_treatment(&args[0]);
            let inner = infer_expression(arg_expr, ctx)?;
            let sql_type = inner.map(|i| i.sql_type).unwrap_or_else(unknown_type);
            Ok(Some(InferredExpr {
                name: "nth_value".to_string(),
                sql_type,
                nullable: true,
                source_table: None,
                has_default: false,
                is_null_literal: false,
            }))
        }
        // Windowed aggregates (`SUM(x) OVER (...)`, `COUNT(*) OVER (...)`, etc.)
        "count" | "sum" | "avg" | "min" | "max" => infer_function_call(func_name, args_body, ctx),
        _ => Ok(None),
    }
}

/// Returns true if `raw_expr` contains an ungrouped aggregate (without `OVER`) or `EXISTS`
/// predicate that guarantees a single-row result when evaluated without `GROUP BY`/`HAVING`/`LIMIT`.
fn expr_guarantees_single_row(raw_expr: &str) -> bool {
    let expr = unwrap_outer_parens(raw_expr);
    if expr.is_empty() || parse_window_call(expr).is_some() {
        return false;
    }
    if EXISTS_PREFIX_RE.is_match(expr) {
        return true;
    }
    if let Some((lhs, _)) = split_pg_cast(expr) {
        return expr_guarantees_single_row(lhs);
    }
    if let Some(m) = CAST_PREFIX_RE.find(expr) {
        let open_pos = m.end() - 1;
        let masked = mask_sql_string_literals(expr);
        if find_matching_paren(&masked, open_pos) == Some(expr.len() - 1) {
            let inner = &expr[open_pos + 1..expr.len() - 1];
            if let Some((cast_lhs, _)) = find_outer_cast_as(inner) {
                return expr_guarantees_single_row(cast_lhs);
            }
        }
    }
    if let Some((then_exprs, else_expr)) = parse_case_branches(expr) {
        return then_exprs.iter().any(|e| expr_guarantees_single_row(e))
            || else_expr.is_some_and(expr_guarantees_single_row);
    }
    if let Some(cap) = FUNC_CALL_HEAD_RE.captures(expr) {
        let open_pos = cap.get(0).unwrap().end() - 1;
        let masked = mask_sql_string_literals(expr);
        if find_matching_paren(&masked, open_pos) == Some(expr.len() - 1) {
            let func = cap[1].to_lowercase();
            let args_body = expr[open_pos + 1..expr.len() - 1].trim();
            return match func.as_str() {
                "count" | "sum" | "avg" | "min" | "max" => true,
                "coalesce" | "ifnull" | "nullif" => split_column_defs(args_body)
                    .iter()
                    .any(|a| expr_guarantees_single_row(a)),
                _ => false,
            };
        }
    }
    false
}

fn infer_scalar_subquery(sub_sql: &str, ctx: &ExprContext<'_>) -> Result<InferredExpr> {
    let supports_returning = ctx.dialect != SqlDialect::MySql;
    let cte_res = resolve_cte_context_for_dialect(
        sub_sql,
        ctx.schema_tables,
        ctx.enums,
        ctx.dialect,
        ctx.source_file,
        supports_returning,
    )?;
    let (effective_tables, main_sub_sql): (&[TableDef], &str) = match &cte_res {
        Some(res) => (&res.effective_tables, &sub_sql[res.main_start..]),
        None => (ctx.schema_tables, sub_sql),
    };

    let sub_table = find_from_table_in_sql(main_sub_sql, effective_tables);
    let cols = resolve_compound_select_columns(
        main_sub_sql,
        sub_table,
        effective_tables,
        ctx.enums,
        ctx.dialect,
        ctx.source_file,
    )?;

    if cols.len() != 1 {
        return Err(SqlcxError::ParseError {
            file: ctx.source_file.to_string(),
            message: format!(
                "scalar subquery must return exactly 1 column, got {}",
                cols.len()
            ),
        });
    }

    let col = &cols[0];
    let masked = mask_sql_string_literals(main_sub_sql);
    let has_from = extract_outer_from_body(&masked).is_some();
    let has_group_having_limit = has_top_level_keyword(&masked, b"GROUP")
        || has_top_level_keyword(&masked, b"HAVING")
        || has_top_level_keyword(&masked, b"LIMIT");
    let single_row_agg = !is_compound_query(main_sub_sql)
        && !has_group_having_limit
        && extract_select_cols_part(main_sub_sql).is_some_and(|proj| {
            let (lhs, _) = split_as_alias(proj);
            expr_guarantees_single_row(lhs)
        });

    // A scalar subquery returns NULL when 0 rows match, except when there is no FROM
    // clause (e.g. `(SELECT 1)`) or it is an ungrouped aggregate without GROUP BY/HAVING/LIMIT
    // (e.g. `(SELECT COUNT(*) FROM posts WHERE user_id = u.id)`).
    let nullable = col.nullable || (has_from && !single_row_agg);

    let derived_name = col.alias.clone().unwrap_or_else(|| col.name.clone());

    Ok(InferredExpr {
        name: if derived_name.is_empty() {
            "subquery".to_string()
        } else {
            derived_name
        },
        sql_type: col.sql_type.clone(),
        nullable,
        source_table: None,
        has_default: false,
        is_null_literal: false,
    })
}

/// Recursively infer the SQL type and nullability of an arbitrary SELECT expression.
/// Returns `Ok(None)` when the expression form is unrecognized.
pub fn infer_expression(raw_expr: &str, ctx: &ExprContext<'_>) -> Result<Option<InferredExpr>> {
    let raw_trimmed = raw_expr.trim();
    let had_outer_parens = raw_trimmed.starts_with('(') && raw_trimmed.ends_with(')');
    let expr = unwrap_outer_parens(raw_trimmed);
    if expr.is_empty() {
        return Ok(None);
    }

    // 0. Scalar SELECT subquery: `(SELECT ...)` or `(WITH ... SELECT ...)`
    if had_outer_parens {
        let masked_expr = mask_sql_string_literals(expr);
        let bytes = masked_expr.as_bytes();
        if keyword_at(bytes, 0, b"SELECT") || keyword_at(bytes, 0, b"WITH") {
            return Ok(Some(infer_scalar_subquery(expr, ctx)?));
        }
    }

    // 1. CASE [expr] WHEN ... THEN ... [ELSE ...] END
    if let Some((then_exprs, else_expr)) = parse_case_branches(expr) {
        let mut branch_results = Vec::new();
        for then_e in then_exprs {
            if let Some(inf) = infer_expression(then_e, ctx)? {
                branch_results.push(inf);
            } else {
                branch_results.push(InferredExpr {
                    name: "case".to_string(),
                    sql_type: unknown_type(),
                    nullable: true,
                    source_table: None,
                    has_default: false,
                    is_null_literal: false,
                });
            }
        }
        let has_else = else_expr.is_some();
        if let Some(else_e) = else_expr {
            if let Some(inf) = infer_expression(else_e, ctx)? {
                branch_results.push(inf);
            } else {
                branch_results.push(InferredExpr {
                    name: "case".to_string(),
                    sql_type: unknown_type(),
                    nullable: true,
                    source_table: None,
                    has_default: false,
                    is_null_literal: false,
                });
            }
        }

        let unified = unify_branch_inferred(&branch_results);
        let nullable = !has_else || branch_results.iter().any(|b| b.nullable);

        return Ok(Some(InferredExpr {
            name: "case".to_string(),
            sql_type: unified,
            nullable,
            source_table: None,
            has_default: false,
            is_null_literal: false,
        }));
    }

    // 2. [NOT] EXISTS (SELECT ...)
    if let Some(m) = EXISTS_PREFIX_RE.find(expr) {
        let open_pos = m.end() - 1;
        let masked = mask_sql_string_literals(expr);
        if find_matching_paren(&masked, open_pos) == Some(expr.len() - 1) {
            return Ok(Some(InferredExpr {
                name: "exists".to_string(),
                sql_type: boolean_type(),
                nullable: false,
                source_table: None,
                has_default: false,
                is_null_literal: false,
            }));
        }
    }

    // 3. Postgres `expr::type` cast (right-associative for chained casts)
    if let Some((lhs, rhs_type)) = split_pg_cast(expr) {
        let inner = infer_expression(lhs, ctx)?;
        let target_type = resolve_cast_sql_type(rhs_type, ctx.dialect, ctx.enums);
        let (name, nullable) = match inner {
            Some(inf) => {
                let derived_name = if matches!(
                    inf.name.as_str(),
                    "literal" | "null" | "bool" | "cast" | "case" | "exists"
                ) {
                    "cast".to_string()
                } else {
                    inf.name
                };
                (derived_name, inf.nullable)
            }
            None => ("cast".to_string(), true),
        };
        return Ok(Some(InferredExpr {
            name,
            sql_type: target_type,
            nullable,
            source_table: None,
            has_default: false,
            is_null_literal: false,
        }));
    }

    // 4. CAST(expr AS type)
    if let Some(m) = CAST_PREFIX_RE.find(expr) {
        let open_pos = m.end() - 1;
        let masked = mask_sql_string_literals(expr);
        if find_matching_paren(&masked, open_pos) == Some(expr.len() - 1) {
            let inner_body = &expr[open_pos + 1..expr.len() - 1];
            if let Some((cast_expr, target_raw)) = find_outer_cast_as(inner_body) {
                let inner = infer_expression(cast_expr, ctx)?;
                let target_type = resolve_cast_sql_type(target_raw, ctx.dialect, ctx.enums);
                let nullable = inner.as_ref().is_none_or(|i| i.nullable);
                return Ok(Some(InferredExpr {
                    name: "cast".to_string(),
                    sql_type: target_type,
                    nullable,
                    source_table: None,
                    has_default: false,
                    is_null_literal: false,
                }));
            }
        }
    }

    // 4.5. Window functions: `ROW_NUMBER() OVER (...)`, `LAG(...) OVER (...)`, `SUM(...) OVER (...)`, etc.
    if let Some((func_name, args_body, ignore_nulls)) = parse_window_call(expr)
        && let Some(inferred) = infer_window_function(&func_name, args_body, ignore_nulls, ctx)?
    {
        return Ok(Some(inferred));
    }

    // 5. Function calls: COUNT, SUM, AVG, MIN, MAX, COALESCE, IFNULL, NULLIF
    if let Some(cap) = FUNC_CALL_HEAD_RE.captures(expr) {
        let open_pos = cap.get(0).unwrap().end() - 1;
        let masked = mask_sql_string_literals(expr);
        if find_matching_paren(&masked, open_pos) == Some(expr.len() - 1) {
            let func_name = cap[1].to_lowercase();
            let args_body = expr[open_pos + 1..expr.len() - 1].trim();
            if let Some(inferred) = infer_function_call(&func_name, args_body, ctx)? {
                return Ok(Some(inferred));
            }
        }
    }

    // 6. Literals (NULL, TRUE/FALSE, strings, numbers)
    if let Some(lit) = parse_literal(expr) {
        return Ok(Some(lit));
    }

    // 6.5. Boolean comparison predicates (e.g. `(xmax = 0) AS inserted`, `bio IS NOT NULL`)
    if has_top_level_comparison(expr) {
        return Ok(Some(InferredExpr {
            name: "bool".to_string(),
            sql_type: boolean_type(),
            nullable: false,
            source_table: None,
            has_default: false,
            is_null_literal: false,
        }));
    }

    // 7. Column reference (qualified or unqualified)
    resolve_column_ref(expr, ctx)
}

fn has_top_level_comparison(expr: &str) -> bool {
    let masked = crate::parser::mask_sql_literals_and_quoted_idents(expr);
    let bytes = masked.as_bytes();
    let mut depth = 0i32;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'(' => depth += 1,
            b')' => depth = (depth - 1).max(0),
            b'=' | b'<' | b'>' if depth == 0 => return true,
            b'!' if depth == 0 && bytes.get(i + 1) == Some(&b'=') => return true,
            _ if depth == 0 && keyword_at(bytes, i, b"IS") => {
                // Check for `IS NULL`, `IS NOT NULL`, `IS TRUE`, `IS FALSE`, `IS DISTINCT FROM`
                let rest = masked[i + 2..].trim_start();
                let rb = rest.as_bytes();
                if keyword_at(rb, 0, b"NULL")
                    || keyword_at(rb, 0, b"NOT")
                    || keyword_at(rb, 0, b"TRUE")
                    || keyword_at(rb, 0, b"FALSE")
                    || keyword_at(rb, 0, b"DISTINCT")
                {
                    return true;
                }
            }
            _ => {}
        }
        i += 1;
    }
    false
}

fn strip_distinct_or_all(arg: &str) -> &str {
    if let Some(m) = DISTINCT_OR_ALL_RE.find(arg) {
        arg[m.end()..].trim()
    } else {
        arg.trim()
    }
}

fn infer_function_call(
    func_name: &str,
    args_body: &str,
    ctx: &ExprContext<'_>,
) -> Result<Option<InferredExpr>> {
    match func_name {
        "count" => {
            let cleaned = strip_distinct_or_all(args_body);
            if cleaned != "*" && !cleaned.is_empty() {
                // Validate inner column reference if present
                let _ = infer_expression(cleaned, ctx)?;
            }
            Ok(Some(InferredExpr {
                name: "count".to_string(),
                sql_type: bigint_type(),
                nullable: false,
                source_table: None,
                has_default: false,
                is_null_literal: false,
            }))
        }
        "sum" => {
            let cleaned = strip_distinct_or_all(args_body);
            let inner = infer_expression(cleaned, ctx)?;
            let sql_type = match inner {
                Some(inf) if is_float_or_decimal_type(&inf.sql_type) => {
                    if inf.sql_type.normalized == "numeric" || inf.sql_type.normalized == "decimal"
                    {
                        inf.sql_type
                    } else {
                        double_type()
                    }
                }
                _ => bigint_type(),
            };
            Ok(Some(InferredExpr {
                name: "sum".to_string(),
                sql_type,
                nullable: true,
                source_table: None,
                has_default: false,
                is_null_literal: false,
            }))
        }
        "avg" => {
            let cleaned = strip_distinct_or_all(args_body);
            if !cleaned.is_empty() {
                let _ = infer_expression(cleaned, ctx)?;
            }
            Ok(Some(InferredExpr {
                name: "avg".to_string(),
                sql_type: double_type(),
                nullable: true,
                source_table: None,
                has_default: false,
                is_null_literal: false,
            }))
        }
        "min" | "max" => {
            let cleaned = strip_distinct_or_all(args_body);
            let inner = infer_expression(cleaned, ctx)?;
            let sql_type = inner.map(|i| i.sql_type).unwrap_or_else(unknown_type);
            Ok(Some(InferredExpr {
                name: func_name.to_string(),
                sql_type,
                nullable: true,
                source_table: None,
                has_default: false,
                is_null_literal: false,
            }))
        }
        "coalesce" | "ifnull" => {
            let args = split_column_defs(args_body);
            if args.is_empty() {
                return Ok(None);
            }
            let mut resolved_args = Vec::with_capacity(args.len());
            for arg in &args {
                if let Some(inf) = infer_expression(arg, ctx)? {
                    resolved_args.push(inf);
                } else {
                    resolved_args.push(InferredExpr {
                        name: func_name.to_string(),
                        sql_type: unknown_type(),
                        nullable: true,
                        source_table: None,
                        has_default: false,
                        is_null_literal: false,
                    });
                }
            }
            let sql_type = unify_branch_inferred(&resolved_args);
            let nullable = resolved_args.iter().all(|a| a.nullable);
            Ok(Some(InferredExpr {
                name: func_name.to_string(),
                sql_type,
                nullable,
                source_table: None,
                has_default: false,
                is_null_literal: false,
            }))
        }
        "nullif" => {
            let args = split_column_defs(args_body);
            if args.len() != 2 {
                return Ok(None);
            }
            let first = infer_expression(&args[0], ctx)?;
            let _ = infer_expression(&args[1], ctx)?;
            let sql_type = first.map(|i| i.sql_type).unwrap_or_else(unknown_type);
            Ok(Some(InferredExpr {
                name: "nullif".to_string(),
                sql_type,
                nullable: true,
                source_table: None,
                has_default: false,
                is_null_literal: false,
            }))
        }
        _ => Ok(None),
    }
}

/// Convert an inferred SELECT expression and optional explicit alias into a `ColumnDef`.
pub fn infer_select_expression(
    lhs: &str,
    alias: Option<&str>,
    ctx: &ExprContext<'_>,
) -> Result<Option<ColumnDef>> {
    let Some(inf) = infer_expression(lhs, ctx)? else {
        return Ok(None);
    };
    Ok(Some(ColumnDef {
        name: inf.name,
        alias: alias.map(|a| strip_ident_quotes(a).to_lowercase()),
        source_table: inf.source_table,
        sql_type: inf.sql_type,
        nullable: inf.nullable,
        has_default: inf.has_default,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::joins::parse_join_clauses;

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
                    col("score", "numeric", SqlTypeCategory::Number, false),
                    col("age", "integer", SqlTypeCategory::Number, true),
                    col("active", "boolean", SqlTypeCategory::Boolean, false),
                    col("created_at", "timestamptz", SqlTypeCategory::Date, false),
                    col("org_id", "integer", SqlTypeCategory::Number, false),
                ],
                primary_key: vec!["id".to_string()],
                unique_constraints: vec![],
                kind: crate::ir::RelationKind::Table,
            },
            TableDef {
                name: "orgs".to_string(),
                columns: vec![
                    col("id", "integer", SqlTypeCategory::Number, false),
                    col("slug", "text", SqlTypeCategory::String, false),
                    col("budget", "double precision", SqlTypeCategory::Number, false),
                ],
                primary_key: vec!["id".to_string()],
                unique_constraints: vec![],
                kind: crate::ir::RelationKind::Table,
            },
        ]
    }

    #[test]
    fn infers_aggregates_and_nullability() {
        let tables = sample_tables();
        let ctx = ExprContext {
            dialect: SqlDialect::Postgres,
            table: Some(&tables[0]),
            alias_map: None,
            schema_tables: &tables,
            enums: &[],
            source_file: "q.sql",
            is_multi_table: false,
        };

        let cnt = infer_select_expression("COUNT(*)", Some("total"), &ctx)
            .unwrap()
            .unwrap();
        assert_eq!(cnt.alias.as_deref(), Some("total"));
        assert_eq!(cnt.sql_type.normalized, "bigint");
        assert_eq!(cnt.sql_type.category, SqlTypeCategory::Number);
        assert!(!cnt.nullable);

        let cnt_distinct = infer_select_expression("COUNT(DISTINCT id)", None, &ctx)
            .unwrap()
            .unwrap();
        assert_eq!(cnt_distinct.name, "count");
        assert!(!cnt_distinct.nullable);

        let sum_int = infer_select_expression("SUM(age)", Some("total_age"), &ctx)
            .unwrap()
            .unwrap();
        assert_eq!(sum_int.sql_type.normalized, "bigint");
        assert!(sum_int.nullable);

        let sum_num = infer_select_expression("SUM(score)", Some("total_score"), &ctx)
            .unwrap()
            .unwrap();
        assert_eq!(sum_num.sql_type.normalized, "numeric");
        assert!(sum_num.nullable);

        let avg = infer_select_expression("AVG(age)", Some("avg_age"), &ctx)
            .unwrap()
            .unwrap();
        assert_eq!(avg.sql_type.normalized, "double precision");
        assert!(avg.nullable);

        let min_ts = infer_select_expression("MIN(created_at)", Some("first_seen"), &ctx)
            .unwrap()
            .unwrap();
        assert_eq!(min_ts.sql_type.category, SqlTypeCategory::Date);
        assert!(min_ts.nullable);

        let max_name = infer_select_expression("MAX(name)", Some("last_name"), &ctx)
            .unwrap()
            .unwrap();
        assert_eq!(max_name.sql_type.category, SqlTypeCategory::String);
        assert!(max_name.nullable);
    }

    #[test]
    fn infers_coalesce_nullability_and_nested_aggregates() {
        let tables = sample_tables();
        let ctx = ExprContext {
            dialect: SqlDialect::Postgres,
            table: Some(&tables[0]),
            alias_map: None,
            schema_tables: &tables,
            enums: &[],
            source_file: "q.sql",
            is_multi_table: false,
        };

        let non_null = infer_select_expression("COALESCE(bio, 'anonymous')", Some("bio"), &ctx)
            .unwrap()
            .unwrap();
        assert_eq!(non_null.sql_type.category, SqlTypeCategory::String);
        assert!(!non_null.nullable);

        let still_null = infer_select_expression("COALESCE(bio, NULL)", Some("bio"), &ctx)
            .unwrap()
            .unwrap();
        assert_eq!(still_null.sql_type.category, SqlTypeCategory::String);
        assert!(still_null.nullable);

        let sum_coalesce =
            infer_select_expression("COALESCE(SUM(age), 0)", Some("total_age"), &ctx)
                .unwrap()
                .unwrap();
        assert_eq!(sum_coalesce.sql_type.normalized, "bigint");
        assert!(!sum_coalesce.nullable);

        let avg_coalesce =
            infer_select_expression("COALESCE(AVG(age), 0.0)", Some("avg_age"), &ctx)
                .unwrap()
                .unwrap();
        assert_eq!(avg_coalesce.sql_type.normalized, "double precision");
        assert!(!avg_coalesce.nullable);
    }

    #[test]
    fn infers_cast_and_postgres_double_colon_casts() {
        let tables = sample_tables();
        let enums = vec![EnumDef {
            name: "user_status".to_string(),
            values: vec!["active".to_string(), "inactive".to_string()],
        }];
        let ctx = ExprContext {
            dialect: SqlDialect::Postgres,
            table: Some(&tables[0]),
            alias_map: None,
            schema_tables: &tables,
            enums: &enums,
            source_file: "q.sql",
            is_multi_table: false,
        };

        let cast_non_null = infer_select_expression("CAST(id AS TEXT)", Some("id_text"), &ctx)
            .unwrap()
            .unwrap();
        assert_eq!(cast_non_null.sql_type.category, SqlTypeCategory::String);
        assert!(!cast_non_null.nullable);

        let cast_nullable = infer_select_expression("CAST(bio AS VARCHAR(128))", None, &ctx)
            .unwrap()
            .unwrap();
        assert_eq!(cast_nullable.sql_type.category, SqlTypeCategory::String);
        assert!(cast_nullable.nullable);

        let pg_cast = infer_select_expression("id::bigint", Some("big_id"), &ctx)
            .unwrap()
            .unwrap();
        assert_eq!(pg_cast.sql_type.normalized, "bigint");
        assert!(!pg_cast.nullable);

        let pg_chained = infer_select_expression("(score::numeric)::text", Some("label"), &ctx)
            .unwrap()
            .unwrap();
        assert_eq!(pg_chained.sql_type.category, SqlTypeCategory::String);
        assert!(!pg_chained.nullable);

        let pg_enum_cast = infer_select_expression("'active'::user_status", Some("status"), &ctx)
            .unwrap()
            .unwrap();
        assert_eq!(pg_enum_cast.sql_type.category, SqlTypeCategory::Enum);
        assert_eq!(
            pg_enum_cast.sql_type.enum_name.as_deref(),
            Some("user_status")
        );
        assert!(!pg_enum_cast.nullable);

        let pg_null_cast = infer_select_expression("NULL::timestamptz", Some("deleted_at"), &ctx)
            .unwrap()
            .unwrap();
        assert_eq!(pg_null_cast.sql_type.category, SqlTypeCategory::Date);
        assert!(pg_null_cast.nullable);
    }

    #[test]
    fn infers_exists_and_case_when_expressions() {
        let tables = sample_tables();
        let ctx = ExprContext {
            dialect: SqlDialect::Postgres,
            table: Some(&tables[0]),
            alias_map: None,
            schema_tables: &tables,
            enums: &[],
            source_file: "q.sql",
            is_multi_table: false,
        };

        let exists = infer_select_expression(
            "EXISTS (SELECT 1 FROM users WHERE id = $1)",
            Some("user_exists"),
            &ctx,
        )
        .unwrap()
        .unwrap();
        assert_eq!(exists.sql_type.category, SqlTypeCategory::Boolean);
        assert!(!exists.nullable);

        let not_exists = infer_select_expression(
            "NOT EXISTS (SELECT 1 FROM users WHERE id = $1)",
            Some("is_missing"),
            &ctx,
        )
        .unwrap()
        .unwrap();
        assert_eq!(not_exists.sql_type.category, SqlTypeCategory::Boolean);
        assert!(!not_exists.nullable);

        let case_with_else = infer_select_expression(
            "CASE WHEN active THEN 'active' ELSE 'disabled' END",
            Some("status_label"),
            &ctx,
        )
        .unwrap()
        .unwrap();
        assert_eq!(case_with_else.sql_type.category, SqlTypeCategory::String);
        assert!(!case_with_else.nullable);

        let case_without_else =
            infer_select_expression("CASE WHEN active THEN name END", Some("active_name"), &ctx)
                .unwrap()
                .unwrap();
        assert_eq!(case_without_else.sql_type.category, SqlTypeCategory::String);
        assert!(case_without_else.nullable);

        let case_nullable_branch = infer_select_expression(
            "CASE WHEN active THEN bio ELSE 'none' END",
            Some("bio_or_none"),
            &ctx,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            case_nullable_branch.sql_type.category,
            SqlTypeCategory::String
        );
        assert!(case_nullable_branch.nullable);

        let case_numeric_widening =
            infer_select_expression("CASE WHEN active THEN 1 ELSE 2.5 END", Some("weight"), &ctx)
                .unwrap()
                .unwrap();
        assert_eq!(
            case_numeric_widening.sql_type.normalized,
            "double precision"
        );
        assert!(!case_numeric_widening.nullable);
    }

    #[test]
    fn propagates_outer_join_nullability_into_coalesce_and_aggregates() {
        let tables = sample_tables();
        let sql = "SELECT u.id, COALESCE(o.slug, 'unassigned') AS org_slug, SUM(o.budget) AS total_budget FROM users u LEFT JOIN orgs o ON u.org_id = o.id";
        let alias_map = parse_join_clauses(sql, &tables, "q.sql").unwrap();
        let ctx = ExprContext {
            dialect: SqlDialect::Postgres,
            table: None,
            alias_map: Some(&alias_map),
            schema_tables: &tables,
            enums: &[],
            source_file: "q.sql",
            is_multi_table: true,
        };

        let coalesced =
            infer_select_expression("COALESCE(o.slug, 'unassigned')", Some("org_slug"), &ctx)
                .unwrap()
                .unwrap();
        assert_eq!(coalesced.sql_type.category, SqlTypeCategory::String);
        assert!(!coalesced.nullable);

        let nullable_cast =
            infer_select_expression("CAST(o.slug AS TEXT)", Some("slug_text"), &ctx)
                .unwrap()
                .unwrap();
        assert_eq!(nullable_cast.sql_type.category, SqlTypeCategory::String);
        assert!(nullable_cast.nullable);

        let sum_budget = infer_select_expression("SUM(o.budget)", Some("total_budget"), &ctx)
            .unwrap()
            .unwrap();
        assert_eq!(sum_budget.sql_type.normalized, "double precision");
        assert!(sum_budget.nullable);
    }

    #[test]
    fn dialect_cast_types_mysql_and_sqlite() {
        let signed = resolve_cast_sql_type("SIGNED", SqlDialect::MySql, &[]);
        assert_eq!(signed.normalized, "bigint");
        assert_eq!(signed.category, SqlTypeCategory::Number);

        let mysql_bool = resolve_cast_sql_type("TINYINT(1)", SqlDialect::MySql, &[]);
        assert_eq!(mysql_bool.category, SqlTypeCategory::Boolean);

        let sqlite_real = resolve_cast_sql_type("REAL", SqlDialect::Sqlite, &[]);
        assert_eq!(sqlite_real.category, SqlTypeCategory::Number);
        assert!(is_float_or_decimal_type(&sqlite_real));
    }

    #[test]
    fn infers_window_ranking_navigation_and_value_functions() {
        let tables = sample_tables();
        let ctx = ExprContext {
            dialect: SqlDialect::Postgres,
            table: Some(&tables[0]),
            alias_map: None,
            schema_tables: &tables,
            enums: &[],
            source_file: "q.sql",
            is_multi_table: false,
        };

        for (sql_expr, alias) in [
            (
                "ROW_NUMBER() OVER (PARTITION BY org_id ORDER BY created_at DESC)",
                "rn",
            ),
            (
                "RANK() OVER (PARTITION BY org_id ORDER BY score DESC)",
                "rk",
            ),
            ("DENSE_RANK() OVER (ORDER BY score DESC)", "drk"),
        ] {
            let col = infer_select_expression(sql_expr, Some(alias), &ctx)
                .unwrap()
                .unwrap();
            assert_eq!(col.alias.as_deref(), Some(alias));
            assert_eq!(col.sql_type.normalized, "bigint");
            assert_eq!(col.sql_type.category, SqlTypeCategory::Number);
            assert!(!col.nullable, "{sql_expr} should be non-null");
        }

        // LAG without default -> nullable, preserves type
        let lag_no_default = infer_select_expression(
            "LAG(score, 1) OVER (PARTITION BY org_id ORDER BY id)",
            Some("prev_score"),
            &ctx,
        )
        .unwrap()
        .unwrap();
        assert_eq!(lag_no_default.sql_type.normalized, "numeric");
        assert!(lag_no_default.nullable);

        // LAG with non-null default on NOT NULL column -> non-null
        let lag_with_default =
            infer_select_expression("LAG(id, 1, 0) OVER (ORDER BY id)", Some("prev_id"), &ctx)
                .unwrap()
                .unwrap();
        assert_eq!(lag_with_default.sql_type.category, SqlTypeCategory::Number);
        assert!(!lag_with_default.nullable);

        // LEAD on nullable column with non-null default -> still nullable (target row may be NULL)
        let lead_nullable_col = infer_select_expression(
            "LEAD(bio, 1, 'none') OVER (ORDER BY id)",
            Some("next_bio"),
            &ctx,
        )
        .unwrap()
        .unwrap();
        assert_eq!(lead_nullable_col.sql_type.category, SqlTypeCategory::String);
        assert!(lead_nullable_col.nullable);

        // FIRST_VALUE / LAST_VALUE preserve inner nullability
        let first_name = infer_select_expression(
            "FIRST_VALUE(name) OVER (PARTITION BY org_id ORDER BY created_at)",
            Some("first_name"),
            &ctx,
        )
        .unwrap()
        .unwrap();
        assert_eq!(first_name.sql_type.category, SqlTypeCategory::String);
        assert!(!first_name.nullable);

        let last_bio = infer_select_expression(
            "LAST_VALUE(bio) OVER (PARTITION BY org_id ORDER BY created_at ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING)",
            Some("last_bio"),
            &ctx,
        )
        .unwrap()
        .unwrap();
        assert_eq!(last_bio.sql_type.category, SqlTypeCategory::String);
        assert!(last_bio.nullable);

        // IGNORE NULLS makes FIRST_VALUE nullable even on a NOT NULL column
        let first_ignore = infer_select_expression(
            "FIRST_VALUE(name) IGNORE NULLS OVER w",
            Some("first_non_null"),
            &ctx,
        )
        .unwrap()
        .unwrap();
        assert_eq!(first_ignore.sql_type.category, SqlTypeCategory::String);
        assert!(first_ignore.nullable);

        // Windowed aggregate + COALESCE composition
        let running_sum = infer_select_expression(
            "COALESCE(SUM(score) OVER (PARTITION BY org_id ORDER BY id), 0)",
            Some("running_score"),
            &ctx,
        )
        .unwrap()
        .unwrap();
        assert_eq!(running_sum.sql_type.category, SqlTypeCategory::Number);
        assert!(!running_sum.nullable);
    }

    #[test]
    fn infers_scalar_subqueries_and_rejects_multi_column_subquery() {
        let tables = sample_tables();
        let ctx = ExprContext {
            dialect: SqlDialect::Postgres,
            table: Some(&tables[0]),
            alias_map: None,
            schema_tables: &tables,
            enums: &[],
            source_file: "q.sql",
            is_multi_table: false,
        };

        // Ungrouped COUNT(*) scalar subquery -> non-null bigint
        let count_sub = infer_select_expression(
            "(SELECT COUNT(*) FROM orgs o WHERE o.id = users.org_id)",
            Some("org_count"),
            &ctx,
        )
        .unwrap()
        .unwrap();
        assert_eq!(count_sub.sql_type.normalized, "bigint");
        assert!(!count_sub.nullable);

        // Non-aggregate scalar subquery -> nullable even when target column is NOT NULL
        let slug_sub = infer_select_expression(
            "(SELECT o.slug FROM orgs o WHERE o.id = users.org_id LIMIT 1)",
            Some("org_slug"),
            &ctx,
        )
        .unwrap()
        .unwrap();
        assert_eq!(slug_sub.sql_type.category, SqlTypeCategory::String);
        assert!(slug_sub.nullable);

        // COALESCE around nullable scalar subquery -> non-null
        let coalesced_sub = infer_select_expression(
            "COALESCE((SELECT o.slug FROM orgs o WHERE o.id = users.org_id LIMIT 1), 'default')",
            Some("org_slug"),
            &ctx,
        )
        .unwrap()
        .unwrap();
        assert_eq!(coalesced_sub.sql_type.category, SqlTypeCategory::String);
        assert!(!coalesced_sub.nullable);

        // Postgres cast on scalar subquery with inner cast in WHERE
        let cast_sub = infer_select_expression(
            "(SELECT COUNT(*) FROM orgs o WHERE o.id = users.org_id::integer)::integer",
            Some("org_count_i32"),
            &ctx,
        )
        .unwrap()
        .unwrap();
        assert_eq!(cast_sub.sql_type.normalized, "integer");
        assert!(!cast_sub.nullable);

        // Multi-column scalar subquery returns a clear parse error
        let err = infer_select_expression(
            "(SELECT o.id, o.slug FROM orgs o LIMIT 1)",
            Some("bad"),
            &ctx,
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("scalar subquery must return exactly 1 column, got 2"),
            "{err}"
        );
    }
}
