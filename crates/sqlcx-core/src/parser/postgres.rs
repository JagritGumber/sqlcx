use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use regex::Regex;

use crate::error::Result;
use crate::ir::{ColumnDef, EnumDef, QueryDef, SqlType, SqlTypeCategory, TableDef};
use crate::parser::cte::resolve_cte_context;
use crate::parser::joins::{parse_join_clauses, resolve_select_columns};
use crate::parser::{
    DatabaseParser, InferredParamCol, apply_column_annotations, build_params,
    extract_insert_cols_and_values, find_from_table_in_sql, mask_sql_string_literals,
    merge_inferred_params, resolve_inferred_param_types, resolve_returning_columns_in_sql,
    split_column_defs, split_query_blocks,
};

// ── Static regex patterns ────────────────────────────────────────────────────

static ENUM_DEF_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)CREATE\s+TYPE\s+(\w+)\s+AS\s+ENUM\s*\(\s*((?:'[^']*'(?:\s*,\s*'[^']*')*)?)\s*\)",
    )
    .unwrap()
});

static ENUM_VAL_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"'([^']*)'").unwrap());

static CONSTRAINT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(PRIMARY\s+KEY|CONSTRAINT|UNIQUE|CHECK|FOREIGN\s+KEY)").unwrap()
});

static COL_NAME_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(\w+)\s+").unwrap());

static COL_TYPE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(\w+)(?:\s*\([^)]*\))?(\[\])?").unwrap());

static NOT_NULL_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\bNOT\s+NULL\b").unwrap());

static DEFAULT_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\bDEFAULT\b").unwrap());

static PK_INLINE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bPRIMARY\s+KEY\b").unwrap());

static UNIQUE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\bUNIQUE\b").unwrap());

static TABLE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)CREATE\s+TABLE\s+(?:IF\s+NOT\s+EXISTS\s+)?(\w+)\s*\(([\s\S]*?)\)\s*;")
        .unwrap()
});

static TABLE_PK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^PRIMARY\s+KEY\s*\(\s*([\w\s,]+)\s*\)").unwrap());

static PARAM_INDEX_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\$(\d+)").unwrap());

static WHERE_PARAM_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)(?:(\w+)\s*\(\s*(?:"?(\w+)"?\.)?"?(\w+)"?\s*\)|(?:"?(\w+)"?\.)?"?(\w+)"?)\s*(?:=|!=|<>|<=?|>=?|(?:NOT\s+)?(?:I?LIKE|IN|IS))\s*\$(\d+)"#,
    )
    .unwrap()
});

// ── Type mapping ─────────────────────────────────────────────────────────────

fn type_category(normalized: &str) -> Option<SqlTypeCategory> {
    match normalized {
        "text" | "varchar" | "char" | "character varying" | "character" | "name" => {
            Some(SqlTypeCategory::String)
        }
        "integer" | "int" | "int2" | "int4" | "int8" | "smallint" | "bigint" | "smallserial"
        | "serial" | "bigserial" | "real" | "double precision" | "numeric" | "decimal"
        | "float" | "float4" | "float8" => Some(SqlTypeCategory::Number),
        "boolean" | "bool" => Some(SqlTypeCategory::Boolean),
        "timestamp"
        | "timestamptz"
        | "date"
        | "time"
        | "timetz"
        | "timestamp without time zone"
        | "timestamp with time zone" => Some(SqlTypeCategory::Date),
        "json" | "jsonb" => Some(SqlTypeCategory::Json),
        "uuid" => Some(SqlTypeCategory::Uuid),
        "bytea" => Some(SqlTypeCategory::Binary),
        _ => None,
    }
}

fn is_serial(normalized: &str) -> bool {
    matches!(normalized, "smallserial" | "serial" | "bigserial")
}

fn resolve_sql_type(raw: &str, enum_names: &HashSet<String>) -> SqlType {
    let trimmed = raw.trim();

    // Array detection
    if let Some(base_raw) = trimmed.strip_suffix("[]") {
        let element = resolve_sql_type(base_raw, enum_names);
        return SqlType {
            raw: trimmed.to_string(),
            normalized: trimmed.to_lowercase(),
            category: element.category.clone(),
            element_type: Some(Box::new(element)),
            enum_name: None,
            enum_values: None,
            json_shape: None,
        };
    }

    let normalized = trimmed.to_lowercase();

    if let Some(cat) = type_category(&normalized) {
        return SqlType {
            raw: trimmed.to_string(),
            normalized,
            category: cat,
            element_type: None,
            enum_name: None,
            enum_values: None,
            json_shape: None,
        };
    }

    // Check for known enum
    if enum_names.contains(&normalized) {
        return SqlType {
            raw: trimmed.to_string(),
            normalized: normalized.clone(),
            category: SqlTypeCategory::Enum,
            element_type: None,
            enum_name: Some(normalized),
            enum_values: None,
            json_shape: None,
        };
    }

    SqlType {
        raw: trimmed.to_string(),
        normalized,
        category: SqlTypeCategory::Unknown,
        element_type: None,
        enum_name: None,
        enum_values: None,
        json_shape: None,
    }
}

// ── Enum parsing ─────────────────────────────────────────────────────────────

fn parse_enum_defs(sql: &str) -> Vec<EnumDef> {
    let mut enums = Vec::new();
    for cap in ENUM_DEF_RE.captures_iter(sql) {
        let name = cap[1].to_lowercase();
        let values_raw = &cap[2];
        let values: Vec<String> = ENUM_VAL_RE
            .captures_iter(values_raw)
            .map(|v| v[1].to_string())
            .collect();
        enums.push(EnumDef { name, values });
    }
    enums
}

// ── Schema parsing (regex-based, matching TS) ────────────────────────────────

const MULTI_WORD_TYPES: &[&str] = &[
    "character varying",
    "double precision",
    "timestamp without time zone",
    "timestamp with time zone",
];

struct ParsedColumn {
    col: ColumnDef,
    is_pk: bool,
    is_unique: bool,
}

fn parse_column_line(line: &str, enum_names: &HashSet<String>) -> Option<ParsedColumn> {
    let line = line.trim();
    if line.is_empty() {
        return None;
    }

    // Skip constraint lines
    if CONSTRAINT_RE.is_match(line) {
        return None;
    }

    // Extract column name (first word)
    let name_cap = COL_NAME_RE.captures(line)?;
    let col_name = name_cap[1].to_lowercase();
    let after_name = &line[name_cap[0].len()..];

    // Determine the type - check multi-word types first, tracking matched byte length safely.
    let mut raw_type: Option<String> = None;
    let mut matched_len = 0usize;
    for mwt in MULTI_WORD_TYPES {
        if after_name.len() >= mwt.len()
            && after_name.is_char_boundary(mwt.len())
            && after_name[..mwt.len()].eq_ignore_ascii_case(mwt)
        {
            let mut end = mwt.len();
            // Optional length/precision e.g. CHARACTER VARYING(255)
            let tail = &after_name[end..];
            if let Some(paren_start) = tail.find('(')
                && tail[..paren_start].chars().all(|c| c.is_ascii_whitespace())
                && let Some(paren_end) = tail[paren_start..].find(')')
            {
                end += paren_start + paren_end + 1;
            }
            if after_name[end..].starts_with("[]") {
                end += 2;
                raw_type = Some(format!("{mwt}[]"));
            } else {
                raw_type = Some((*mwt).to_string());
            }
            matched_len = end;
            break;
        }
    }
    if raw_type.is_none()
        && let Some(cap) = COL_TYPE_RE.captures(after_name)
    {
        let base = &cap[1];
        let is_array = cap.get(2).is_some();
        raw_type = Some(if is_array {
            format!("{base}[]")
        } else {
            base.to_string()
        });
        matched_len = cap[0].len();
    }
    let raw_type = raw_type.unwrap_or_else(|| "unknown".to_string());

    let rest = &after_name[matched_len..];

    let is_not_null = NOT_NULL_RE.is_match(rest);
    let has_default_kw = DEFAULT_RE.is_match(rest);
    let is_serial_type = is_serial(&raw_type.to_lowercase());
    let is_pk = PK_INLINE_RE.is_match(rest);
    let is_unique = UNIQUE_RE.is_match(rest);

    let sql_type = resolve_sql_type(&raw_type, enum_names);

    Some(ParsedColumn {
        col: ColumnDef {
            name: col_name,
            alias: None,
            source_table: None,
            sql_type,
            nullable: !is_not_null,
            has_default: has_default_kw || is_serial_type,
        },
        is_pk,
        is_unique,
    })
}

fn parse_schema_tables(sql: &str, enum_names: &HashSet<String>) -> Vec<TableDef> {
    let mut tables = Vec::new();

    for cap in TABLE_RE.captures_iter(sql) {
        let table_name = cap[1].to_lowercase();
        let body = &cap[2];

        let mut columns = Vec::new();
        let mut primary_key: Vec<String> = Vec::new();
        let mut unique_constraints: Vec<Vec<String>> = Vec::new();

        // Split body into lines, track comments for annotations
        let raw_lines: Vec<&str> = body.lines().collect();
        let mut pending_comment = String::new();
        let mut non_comment_buf = String::new();
        let mut comment_map: HashMap<usize, String> = HashMap::new();

        for raw_line in &raw_lines {
            let trimmed = raw_line.trim();
            if trimmed.starts_with("--") {
                if !pending_comment.is_empty() {
                    pending_comment.push('\n');
                }
                pending_comment.push_str(trimmed);
            } else {
                let before = split_column_defs(&non_comment_buf)
                    .iter()
                    .filter(|d| !d.is_empty())
                    .count();
                if !non_comment_buf.is_empty() {
                    non_comment_buf.push('\n');
                }
                non_comment_buf.push_str(raw_line);
                let after = split_column_defs(&non_comment_buf)
                    .iter()
                    .filter(|d| !d.is_empty())
                    .count();

                if after > before && !pending_comment.is_empty() {
                    comment_map.insert(before, pending_comment.clone());
                    pending_comment.clear();
                } else if after == before {
                    // Still accumulating same def
                } else {
                    pending_comment.clear();
                }
            }
        }

        let lines = split_column_defs(&non_comment_buf);

        for (i, line) in lines.iter().enumerate() {
            let trimmed = line.trim();

            // Table-level PRIMARY KEY constraint
            if let Some(pk_cap) = TABLE_PK_RE.captures(trimmed) {
                for col in pk_cap[1].split(',') {
                    primary_key.push(col.trim().to_lowercase());
                }
                continue;
            }

            let Some(mut parsed) = parse_column_line(trimmed, enum_names) else {
                continue;
            };

            // Apply annotations from comment above this column
            if let Some(comment) = comment_map.get(&i) {
                apply_column_annotations(&mut parsed.col, comment, trimmed);
            }

            if parsed.is_pk {
                primary_key.push(parsed.col.name.clone());
            }
            if parsed.is_unique {
                unique_constraints.push(vec![parsed.col.name.clone()]);
            }
            columns.push(parsed.col);
        }

        // PK columns are implicitly NOT NULL
        for col in &mut columns {
            if primary_key.contains(&col.name) {
                col.nullable = false;
                if is_serial(&col.sql_type.normalized) {
                    col.has_default = true;
                }
            }
        }

        tables.push(TableDef {
            name: table_name,
            columns,
            primary_key,
            unique_constraints,
        });
    }

    tables
}

// ── Query parsing ────────────────────────────────────────────────────────────

fn extract_param_indices(sql: &str) -> Vec<u32> {
    let masked = mask_sql_string_literals(sql);
    let mut indices: HashSet<u32> = HashSet::new();
    for cap in PARAM_INDEX_RE.captures_iter(&masked) {
        if let Ok(idx) = cap[1].parse::<u32>()
            && idx > 0
        {
            indices.insert(idx);
        }
    }
    let mut sorted: Vec<u32> = indices.into_iter().collect();
    sorted.sort();
    sorted
}

fn infer_param_columns(sql: &str) -> HashMap<u32, InferredParamCol> {
    let masked = mask_sql_string_literals(sql);
    let mut result = HashMap::new();

    // INSERT pattern (handles literals and function calls in VALUES)
    if let Some((cols, values)) = extract_insert_cols_and_values(&masked) {
        for (i, val_expr) in values.iter().enumerate() {
            if let Some(col) = cols.get(i) {
                for cap in PARAM_INDEX_RE.captures_iter(val_expr) {
                    if let Ok(idx) = cap[1].parse::<u32>()
                        && idx > 0
                    {
                        result.insert(idx, InferredParamCol::new(None, col.clone()));
                    }
                }
            }
        }
        return result;
    }

    // WHERE/SET pattern (handles optional qualifier e.g. `o.slug = $1` and `FUNC(u.email) = $1`)
    let sql_keywords: HashSet<&str> = [
        "not", "and", "or", "where", "set", "when", "then", "else", "case", "between", "exists",
        "any", "all", "some", "having",
    ]
    .into_iter()
    .collect();

    for cap in WHERE_PARAM_RE.captures_iter(&masked) {
        if let Ok(idx) = cap[6].parse::<u32>()
            && idx > 0
        {
            if cap.get(1).is_some() && cap.get(3).is_some() {
                let qualifier = cap.get(2).map(|m| m.as_str().to_lowercase());
                let col = cap[3].to_lowercase();
                result.insert(idx, InferredParamCol::new(qualifier, col));
            } else if let Some(m) = cap.get(5) {
                let word = m.as_str().to_lowercase();
                if !sql_keywords.contains(word.as_str()) {
                    let qualifier = cap.get(4).map(|q| q.as_str().to_lowercase());
                    result.insert(idx, InferredParamCol::new(qualifier, word));
                }
            }
        }
    }

    result
}

fn resolve_return_columns(
    sql: &str,
    table: Option<&TableDef>,
    schema_tables: &[TableDef],
    source_file: &str,
) -> Result<Vec<ColumnDef>> {
    // Check RETURNING clause first
    if let Some(returning) = resolve_returning_columns_in_sql(sql, table) {
        return Ok(returning);
    }

    resolve_select_columns(sql, table, schema_tables, source_file)
}

// ── Public API ───────────────────────────────────────────────────────────────

pub struct PostgresParser;

impl PostgresParser {
    pub fn new() -> Self {
        Self
    }
}

impl Default for PostgresParser {
    fn default() -> Self {
        Self::new()
    }
}

impl DatabaseParser for PostgresParser {
    fn parse_schema(&self, sql: &str) -> Result<(Vec<TableDef>, Vec<EnumDef>)> {
        let enums = parse_enum_defs(sql);
        let enum_names: HashSet<String> = enums.iter().map(|e| e.name.clone()).collect();
        let tables = parse_schema_tables(sql, &enum_names);
        Ok((tables, enums))
    }

    fn parse_queries(
        &self,
        sql: &str,
        tables: &[TableDef],
        enums: &[EnumDef],
        source_file: &str,
    ) -> Result<Vec<QueryDef>> {
        let _ = enums; // available for future use
        let blocks = split_query_blocks(sql);
        let mut queries = Vec::new();

        for block in blocks {
            let cte_res = resolve_cte_context(&block.sql, tables, source_file, true)?;
            let (effective_tables, main_sql): (&[TableDef], &str) = match &cte_res {
                Some(res) => (&res.effective_tables, &block.sql[res.main_start..]),
                None => (tables, &block.sql),
            };

            let table = find_from_table_in_sql(main_sql, effective_tables);
            let alias_map = parse_join_clauses(main_sql, effective_tables, source_file).ok();
            let param_indices = extract_param_indices(&block.sql);

            let mut inferred_cols = HashMap::new();
            if let Some(res) = &cte_res {
                for (start, end, scope_tables) in &res.cte_scopes {
                    let cte_sql = &block.sql[*start..*end];
                    let cte_table = find_from_table_in_sql(cte_sql, scope_tables);
                    let cte_alias_map = parse_join_clauses(cte_sql, scope_tables, source_file).ok();
                    let mut cte_inferred = infer_param_columns(cte_sql);
                    resolve_inferred_param_types(
                        &mut cte_inferred,
                        cte_table,
                        cte_alias_map.as_ref(),
                    );
                    merge_inferred_params(&mut inferred_cols, cte_inferred);
                }
            }
            let mut main_inferred = infer_param_columns(main_sql);
            resolve_inferred_param_types(&mut main_inferred, table, alias_map.as_ref());
            merge_inferred_params(&mut inferred_cols, main_inferred);

            let params = build_params(
                &block.comments,
                table,
                alias_map.as_ref(),
                param_indices,
                inferred_cols,
            );
            let returns = resolve_return_columns(main_sql, table, effective_tables, source_file)?;

            let clean_sql = block
                .sql
                .trim_end()
                .trim_end_matches(';')
                .trim()
                .to_string();

            queries.push(QueryDef {
                name: block.name,
                command: block.command,
                sql: clean_sql,
                params,
                returns,
                source_file: source_file.to_string(),
            });
        }

        Ok(queries)
    }
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::{QueryCommand, SqlTypeCategory};
    use crate::parser::DatabaseParser;

    const SCHEMA_SQL: &str = include_str!("../../../../tests/fixtures/schema.sql");
    const QUERIES_SQL: &str = include_str!("../../../../tests/fixtures/queries/users.sql");

    #[test]
    fn parses_enum_type() {
        let parser = PostgresParser::new();
        let (_, enums) = parser.parse_schema(SCHEMA_SQL).unwrap();
        assert_eq!(enums.len(), 1);
        assert_eq!(enums[0].name, "user_status");
        assert_eq!(enums[0].values, vec!["active", "inactive", "banned"]);
    }

    #[test]
    fn parses_users_table() {
        let parser = PostgresParser::new();
        let (tables, _) = parser.parse_schema(SCHEMA_SQL).unwrap();
        let users = tables.iter().find(|t| t.name == "users").unwrap();
        assert_eq!(users.columns.len(), 7);
        assert_eq!(users.primary_key, vec!["id"]);

        let id_col = &users.columns[0];
        assert_eq!(id_col.name, "id");
        assert_eq!(id_col.sql_type.category, SqlTypeCategory::Number);
        assert!(id_col.has_default); // SERIAL has implicit default
        assert!(!id_col.nullable);

        let bio_col = users.columns.iter().find(|c| c.name == "bio").unwrap();
        assert!(bio_col.nullable);

        let tags_col = users.columns.iter().find(|c| c.name == "tags").unwrap();
        assert!(tags_col.sql_type.element_type.is_some());
    }

    #[test]
    fn parses_posts_table() {
        let parser = PostgresParser::new();
        let (tables, _) = parser.parse_schema(SCHEMA_SQL).unwrap();
        let posts = tables.iter().find(|t| t.name == "posts").unwrap();
        assert_eq!(posts.columns.len(), 6);
    }

    #[test]
    fn parses_get_user_query() {
        let parser = PostgresParser::new();
        let (tables, enums) = parser.parse_schema(SCHEMA_SQL).unwrap();
        let queries = parser
            .parse_queries(QUERIES_SQL, &tables, &enums, "queries/users.sql")
            .unwrap();
        let get_user = queries.iter().find(|q| q.name == "GetUser").unwrap();
        assert_eq!(get_user.command, QueryCommand::One);
        assert_eq!(get_user.params.len(), 1);
        assert_eq!(get_user.params[0].name, "id");
        assert_eq!(get_user.returns.len(), 7); // SELECT * returns all columns
    }

    #[test]
    fn parses_list_users_partial_select() {
        let parser = PostgresParser::new();
        let (tables, enums) = parser.parse_schema(SCHEMA_SQL).unwrap();
        let queries = parser
            .parse_queries(QUERIES_SQL, &tables, &enums, "queries/users.sql")
            .unwrap();
        let list_users = queries.iter().find(|q| q.name == "ListUsers").unwrap();
        assert_eq!(list_users.command, QueryCommand::Many);
        assert_eq!(list_users.returns.len(), 3); // SELECT id, name, email
    }

    #[test]
    fn parses_create_user_exec() {
        let parser = PostgresParser::new();
        let (tables, enums) = parser.parse_schema(SCHEMA_SQL).unwrap();
        let queries = parser
            .parse_queries(QUERIES_SQL, &tables, &enums, "queries/users.sql")
            .unwrap();
        let create_user = queries.iter().find(|q| q.name == "CreateUser").unwrap();
        assert_eq!(create_user.command, QueryCommand::Exec);
        assert_eq!(create_user.params.len(), 3);
        assert!(create_user.returns.is_empty());
    }

    #[test]
    fn parses_delete_user_execresult() {
        let parser = PostgresParser::new();
        let (tables, enums) = parser.parse_schema(SCHEMA_SQL).unwrap();
        let queries = parser
            .parse_queries(QUERIES_SQL, &tables, &enums, "queries/users.sql")
            .unwrap();
        let delete_user = queries.iter().find(|q| q.name == "DeleteUser").unwrap();
        assert_eq!(delete_user.command, QueryCommand::ExecResult);
    }

    #[test]
    fn parses_param_overrides() {
        let parser = PostgresParser::new();
        let (tables, enums) = parser.parse_schema(SCHEMA_SQL).unwrap();
        let queries = parser
            .parse_queries(QUERIES_SQL, &tables, &enums, "queries/users.sql")
            .unwrap();
        let date_range = queries
            .iter()
            .find(|q| q.name == "ListUsersByDateRange")
            .unwrap();
        assert_eq!(date_range.params[0].name, "start_date");
        assert_eq!(date_range.params[1].name, "end_date");
    }

    #[test]
    fn resolve_type_maps_common_types() {
        let enums = HashSet::new();

        let text = resolve_sql_type("TEXT", &enums);
        assert_eq!(text.category, SqlTypeCategory::String);

        let int = resolve_sql_type("INTEGER", &enums);
        assert_eq!(int.category, SqlTypeCategory::Number);

        let bool_t = resolve_sql_type("BOOLEAN", &enums);
        assert_eq!(bool_t.category, SqlTypeCategory::Boolean);

        let ts = resolve_sql_type("TIMESTAMP", &enums);
        assert_eq!(ts.category, SqlTypeCategory::Date);

        let json = resolve_sql_type("JSONB", &enums);
        assert_eq!(json.category, SqlTypeCategory::Json);

        let uuid = resolve_sql_type("UUID", &enums);
        assert_eq!(uuid.category, SqlTypeCategory::Uuid);

        let bytea = resolve_sql_type("BYTEA", &enums);
        assert_eq!(bytea.category, SqlTypeCategory::Binary);
    }

    #[test]
    fn resolve_type_array() {
        let enums = HashSet::new();
        let arr = resolve_sql_type("TEXT[]", &enums);
        assert_eq!(arr.category, SqlTypeCategory::String);
        assert!(arr.element_type.is_some());
        assert_eq!(arr.element_type.unwrap().category, SqlTypeCategory::String);
    }

    #[test]
    fn resolve_type_enum() {
        let mut enums = HashSet::new();
        enums.insert("user_status".to_string());
        let t = resolve_sql_type("user_status", &enums);
        assert_eq!(t.category, SqlTypeCategory::Enum);
        assert_eq!(t.enum_name, Some("user_status".to_string()));
    }

    #[test]
    fn infer_insert_params() {
        let sql = "INSERT INTO users (name, email, bio) VALUES ($1, $2, $3)";
        let cols = infer_param_columns(sql);
        assert_eq!(cols.get(&1).map(|c| c.column.as_str()), Some("name"));
        assert_eq!(cols.get(&2).map(|c| c.column.as_str()), Some("email"));
        assert_eq!(cols.get(&3).map(|c| c.column.as_str()), Some("bio"));
    }

    #[test]
    fn infer_where_params() {
        let sql = "SELECT * FROM users WHERE id = $1";
        let cols = infer_param_columns(sql);
        assert_eq!(cols.get(&1).map(|c| c.column.as_str()), Some("id"));
    }

    #[test]
    fn split_query_blocks_basic() {
        let blocks = split_query_blocks(
            "-- name: GetUser :one\nSELECT * FROM users WHERE id = $1;\n\n-- name: ListUsers :many\nSELECT id, name FROM users;",
        );
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].name, "GetUser");
        assert_eq!(blocks[1].name, "ListUsers");
    }

    #[test]
    fn resolve_parser_postgres() {
        let parser = crate::parser::resolve_parser("postgres");
        assert!(parser.is_ok());
    }

    #[test]
    fn resolve_parser_mysql() {
        let parser = crate::parser::resolve_parser("mysql");
        assert!(parser.is_ok());
    }

    #[test]
    fn resolve_parser_sqlite() {
        let parser = crate::parser::resolve_parser("sqlite");
        assert!(parser.is_ok());
    }

    #[test]
    fn resolve_parser_unknown() {
        let parser = crate::parser::resolve_parser("oracle");
        assert!(parser.is_err());
    }

    // ── INNER JOIN path tests ────────────────────────────────────────────────

    fn join_schema() -> &'static str {
        r#"
        CREATE TABLE users (
          id INTEGER PRIMARY KEY,
          name TEXT NOT NULL,
          org_id INTEGER NOT NULL
        );
        CREATE TABLE orgs (
          id INTEGER PRIMARY KEY,
          slug TEXT NOT NULL
        );
        "#
    }

    #[test]
    fn inner_join_resolves_qualified_columns() {
        let parser = PostgresParser::new();
        let (tables, enums) = parser.parse_schema(join_schema()).unwrap();
        let sql = "-- name: GetUserWithOrg :one\nSELECT users.name, orgs.slug FROM users INNER JOIN orgs ON users.org_id = orgs.id WHERE users.id = $1;";
        let queries = parser.parse_queries(sql, &tables, &enums, "q.sql").unwrap();
        assert_eq!(queries.len(), 1);
        let q = &queries[0];
        assert_eq!(q.returns.len(), 2);
        assert_eq!(q.returns[0].name, "name");
        assert_eq!(q.returns[0].source_table.as_deref(), Some("users"));
        assert_eq!(q.returns[1].name, "slug");
        assert_eq!(q.returns[1].source_table.as_deref(), Some("orgs"));
    }

    #[test]
    fn inner_join_accepts_aliases_and_as() {
        let parser = PostgresParser::new();
        let (tables, enums) = parser.parse_schema(join_schema()).unwrap();
        let sql = "-- name: Listing :many\nSELECT u.id AS user_id, o.slug AS org_slug FROM users u INNER JOIN orgs o ON u.org_id = o.id;";
        let queries = parser.parse_queries(sql, &tables, &enums, "q.sql").unwrap();
        let q = &queries[0];
        assert_eq!(q.returns[0].name, "id");
        assert_eq!(q.returns[0].alias.as_deref(), Some("user_id"));
        assert_eq!(q.returns[0].source_table.as_deref(), Some("users"));
        assert_eq!(q.returns[1].alias.as_deref(), Some("org_slug"));
        assert_eq!(q.returns[1].source_table.as_deref(), Some("orgs"));
    }

    #[test]
    fn inner_join_rejects_select_star() {
        let parser = PostgresParser::new();
        let (tables, enums) = parser.parse_schema(join_schema()).unwrap();
        let sql = "-- name: Everything :many\nSELECT * FROM users INNER JOIN orgs ON users.org_id = orgs.id;";
        let err = parser
            .parse_queries(sql, &tables, &enums, "q.sql")
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("SELECT * across multi-table JOINs")
        );
    }

    #[test]
    fn outer_joins_propagate_nullability() {
        let parser = PostgresParser::new();
        let (tables, enums) = parser.parse_schema(join_schema()).unwrap();

        let left_sql = "-- name: WithLeft :many\nSELECT u.id AS user_id, o.slug FROM users u LEFT JOIN orgs o ON u.org_id = o.id;";
        let left_q = &parser
            .parse_queries(left_sql, &tables, &enums, "q.sql")
            .unwrap()[0];
        assert!(!left_q.returns[0].nullable);
        assert!(left_q.returns[1].nullable);

        let right_sql = "-- name: WithRight :many\nSELECT u.id AS user_id, o.slug FROM users u RIGHT OUTER JOIN orgs o ON u.org_id = o.id;";
        let right_q = &parser
            .parse_queries(right_sql, &tables, &enums, "q.sql")
            .unwrap()[0];
        assert!(right_q.returns[0].nullable);
        assert!(!right_q.returns[1].nullable);

        let full_sql = "-- name: WithFull :many\nSELECT u.id AS user_id, o.slug FROM users u FULL OUTER JOIN orgs o ON u.org_id = o.id;";
        let full_q = &parser
            .parse_queries(full_sql, &tables, &enums, "q.sql")
            .unwrap()[0];
        assert!(full_q.returns[0].nullable);
        assert!(full_q.returns[1].nullable);
    }

    #[test]
    fn single_table_qualified_selects_and_alias_resolve() {
        let parser = PostgresParser::new();
        let (tables, enums) = parser.parse_schema(join_schema()).unwrap();
        let sql = "-- name: GetByAlias :one\nSELECT u.id, u.name AS display_name FROM users u WHERE u.id = $1;";
        let queries = parser.parse_queries(sql, &tables, &enums, "q.sql").unwrap();
        let q = &queries[0];
        assert_eq!(q.returns.len(), 2);
        assert_eq!(q.returns[0].name, "id");
        assert_eq!(q.returns[0].source_table.as_deref(), Some("users"));
        assert!(!q.returns[0].nullable);
        assert_eq!(q.returns[1].name, "name");
        assert_eq!(q.returns[1].alias.as_deref(), Some("display_name"));
        assert_eq!(q.params.len(), 1);
        assert_eq!(q.params[0].name, "id");
        assert_eq!(q.params[0].sql_type.category, SqlTypeCategory::Number);

        let bad_sql = "-- name: BadQual :one\nSELECT wrong.id FROM users u WHERE u.id = $1;";
        let err = parser
            .parse_queries(bad_sql, &tables, &enums, "q.sql")
            .unwrap_err();
        assert!(err.to_string().contains("unknown table qualifier `wrong`"));
    }

    #[test]
    fn join_in_subquery_does_not_route_outer_to_multi_table() {
        // The outer FROM is single-table (`users`). The JOIN lives inside
        // a subquery. The outer query must use the single-table path — if
        // we routed to the multi-table resolver, the unqualified outer
        // `id` select would fail with "requires qualified columns".
        let parser = PostgresParser::new();
        let (tables, enums) = parser.parse_schema(join_schema()).unwrap();
        let sql = "-- name: SubquerySafe :many\nSELECT id FROM users WHERE id IN (SELECT users.id FROM users INNER JOIN orgs ON users.org_id = orgs.id);";
        let queries = parser.parse_queries(sql, &tables, &enums, "q.sql").unwrap();
        assert_eq!(queries[0].returns.len(), 1);
        assert_eq!(queries[0].returns[0].name, "id");
        assert_eq!(queries[0].returns[0].source_table, None);
    }

    #[test]
    fn parses_inline_enum_and_json_column_annotations() {
        let parser = PostgresParser::new();
        let schema = r#"
CREATE TABLE articles (
  id SERIAL PRIMARY KEY,
  -- @enum("draft", "published", "archived")
  status TEXT NOT NULL DEFAULT 'draft',
  -- @json({ theme: string, tags: string[], count: number? })
  metadata JSONB
);
"#;
        let (tables, _) = parser.parse_schema(schema).unwrap();
        assert_eq!(tables.len(), 1);
        let status = tables[0]
            .columns
            .iter()
            .find(|c| c.name == "status")
            .unwrap();
        assert_eq!(status.sql_type.category, SqlTypeCategory::Enum);
        assert_eq!(
            status.sql_type.enum_values,
            Some(vec![
                "draft".to_string(),
                "published".to_string(),
                "archived".to_string()
            ])
        );

        let metadata = tables[0]
            .columns
            .iter()
            .find(|c| c.name == "metadata")
            .unwrap();
        assert!(metadata.sql_type.json_shape.is_some());
    }

    #[test]
    fn parse_column_line_does_not_panic_on_short_unmatched_type() {
        let enums = HashSet::new();
        let parsed = parse_column_line("foo !", &enums).unwrap();
        assert_eq!(parsed.col.name, "foo");
        assert_eq!(parsed.col.sql_type.category, SqlTypeCategory::Unknown);
    }

    #[test]
    fn parses_smallserial_and_parameterized_array_types() {
        let parser = PostgresParser::new();
        let schema = r#"
CREATE TABLE metrics (
  id SMALLSERIAL PRIMARY KEY,
  codes VARCHAR(32)[] NOT NULL,
  labels CHARACTER VARYING(64)[],
  amount NUMERIC(10, 2) NOT NULL
);
"#;
        let (tables, _) = parser.parse_schema(schema).unwrap();
        let m = &tables[0];
        let id = m.columns.iter().find(|c| c.name == "id").unwrap();
        assert_eq!(id.sql_type.category, SqlTypeCategory::Number);
        assert!(id.has_default);
        assert!(!id.nullable);

        let codes = m.columns.iter().find(|c| c.name == "codes").unwrap();
        assert!(codes.sql_type.element_type.is_some());
        assert_eq!(codes.sql_type.category, SqlTypeCategory::String);
        assert!(!codes.nullable);

        let labels = m.columns.iter().find(|c| c.name == "labels").unwrap();
        assert!(labels.sql_type.element_type.is_some());
        assert!(labels.nullable);

        let amount = m.columns.iter().find(|c| c.name == "amount").unwrap();
        assert_eq!(amount.sql_type.category, SqlTypeCategory::Number);
        assert!(!amount.nullable);
    }

    #[test]
    fn ignores_dollar_placeholders_inside_string_literals() {
        let parser = PostgresParser::new();
        let (tables, enums) = parser.parse_schema(SCHEMA_SQL).unwrap();
        let sql = "-- name: FindPriced :many\nSELECT id, name FROM users WHERE bio != 'cost $100' AND name != 'O''Brien $2' AND id = $1;";
        let queries = parser.parse_queries(sql, &tables, &enums, "q.sql").unwrap();
        assert_eq!(queries[0].params.len(), 1);
        assert_eq!(queries[0].params[0].index, 1);
        assert_eq!(queries[0].params[0].name, "id");
        assert_eq!(
            queries[0].params[0].sql_type.category,
            SqlTypeCategory::Number
        );
    }

    #[test]
    fn infers_insert_params_with_mixed_literals_and_functions() {
        let parser = PostgresParser::new();
        let (tables, enums) = parser.parse_schema(SCHEMA_SQL).unwrap();
        let sql = "-- name: CreateActiveUser :one\nINSERT INTO users (name, status, email, created_at) VALUES ($1, 'active', $2, NOW()) RETURNING id AS user_id, email;";
        let queries = parser.parse_queries(sql, &tables, &enums, "q.sql").unwrap();
        let q = &queries[0];
        assert_eq!(q.params.len(), 2);
        assert_eq!(q.params[0].name, "name");
        assert_eq!(q.params[0].sql_type.category, SqlTypeCategory::String);
        assert_eq!(q.params[1].name, "email");
        assert_eq!(q.params[1].sql_type.category, SqlTypeCategory::String);
        assert_eq!(q.returns.len(), 2);
        assert_eq!(q.returns[0].name, "id");
        assert_eq!(q.returns[0].alias.as_deref(), Some("user_id"));
        assert_eq!(q.returns[0].sql_type.category, SqlTypeCategory::Number);
        assert_eq!(q.returns[1].name, "email");
    }

    #[test]
    fn inner_join_resolves_qualified_where_param_type_from_joined_table() {
        let parser = PostgresParser::new();
        let (tables, enums) = parser.parse_schema(join_schema()).unwrap();
        let sql = "-- name: FindByOrgSlug :many\nSELECT u.id AS user_id, o.slug FROM users u INNER JOIN orgs o ON u.org_id = o.id WHERE o.slug = $1;";
        let queries = parser.parse_queries(sql, &tables, &enums, "q.sql").unwrap();
        let q = &queries[0];
        assert_eq!(q.params.len(), 1);
        assert_eq!(q.params[0].name, "slug");
        assert_eq!(q.params[0].sql_type.category, SqlTypeCategory::String);
    }

    #[test]
    fn cte_infers_columns_joins_and_scoped_params() {
        let parser = PostgresParser::new();
        let (tables, enums) = parser.parse_schema(join_schema()).unwrap();
        let sql = r#"
-- name: FindActiveMembers :many
WITH active_users AS (
  SELECT id, name, org_id FROM users WHERE name = $1
)
SELECT au.id AS user_id, au.name, o.slug
FROM active_users au
LEFT JOIN orgs o ON au.org_id = o.id
WHERE o.slug = $2;
"#;
        let queries = parser.parse_queries(sql, &tables, &enums, "q.sql").unwrap();
        let q = &queries[0];
        assert_eq!(q.returns.len(), 3);
        assert_eq!(q.returns[0].name, "id");
        assert_eq!(q.returns[0].alias.as_deref(), Some("user_id"));
        assert!(!q.returns[0].nullable);
        assert_eq!(q.returns[2].name, "slug");
        assert!(q.returns[2].nullable);

        assert_eq!(q.params.len(), 2);
        assert_eq!(q.params[0].name, "name");
        assert_eq!(q.params[0].sql_type.category, SqlTypeCategory::String);
        assert_eq!(q.params[1].name, "slug");
        assert_eq!(q.params[1].sql_type.category, SqlTypeCategory::String);
    }

    #[test]
    fn cte_with_returning_and_explicit_columns() {
        let parser = PostgresParser::new();
        let (tables, enums) = parser.parse_schema(join_schema()).unwrap();
        let sql = r#"
-- name: CreateAndFetch :one
WITH inserted (uid, uname) AS (
  INSERT INTO users (name, org_id) VALUES ($1, $2) RETURNING id, name
)
SELECT uid, uname FROM inserted;
"#;
        let queries = parser.parse_queries(sql, &tables, &enums, "q.sql").unwrap();
        let q = &queries[0];
        assert_eq!(q.params.len(), 2);
        assert_eq!(q.params[0].name, "name");
        assert_eq!(q.params[0].sql_type.category, SqlTypeCategory::String);
        assert_eq!(q.params[1].name, "org_id");
        assert_eq!(q.params[1].sql_type.category, SqlTypeCategory::Number);
        assert_eq!(q.returns.len(), 2);
        assert_eq!(q.returns[0].name, "uid");
        assert_eq!(q.returns[0].sql_type.category, SqlTypeCategory::Number);
        assert_eq!(q.returns[1].name, "uname");
        assert_eq!(q.returns[1].sql_type.category, SqlTypeCategory::String);
    }
}
