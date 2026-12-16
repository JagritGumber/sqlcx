use std::collections::HashMap;
use std::sync::LazyLock;

use regex::Regex;

use crate::error::Result;
use crate::ir::{ColumnDef, EnumDef, QueryDef, RelationKind, SqlType, SqlTypeCategory, TableDef};
use crate::parser::compound::{resolve_compound_select_columns, split_compound_branches};
use crate::parser::cte::resolve_cte_context_for_dialect;
use crate::parser::ddl::{
    TableConstraint, extract_create_table_blocks, parse_column_flags, parse_table_constraint,
    push_unique_constraint, push_unique_pk, read_sql_ident, split_table_body_items,
};
use crate::parser::diagnostics::ensure_query_diagnostics_clean;
use crate::parser::expr::SqlDialect;
use crate::parser::joins::parse_join_clauses;
use crate::parser::named_params::{NamedParamDialect, rewrite_named_params};
use crate::parser::views::resolve_views_into_tables;
use crate::parser::{
    DatabaseParser, QmarkAndSlicePositions, apply_column_annotations, apply_named_param_meta,
    build_params, extract_subquery_spans, find_from_table_in_sql,
    infer_qmark_param_columns_in_span, mask_sql_string_literals, merge_inferred_params,
    resolve_inferred_param_types, split_query_blocks,
};

// ── Static regex patterns ────────────────────────────────────────────────────

static ENUM_TYPE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^ENUM\s*\(\s*((?:'[^']*'(?:\s*,\s*'[^']*')*)?)\s*\)").unwrap()
});

static ENUM_VAL_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"'([^']*)'").unwrap());

static TINYINT_BOOL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^TINYINT\s*\(\s*1\s*\)").unwrap());

static BASE_TYPE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^(\w+)").unwrap());

static ENUM_COL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(ENUM\s*\([^)]*\))").unwrap());

static COL_TYPE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(\w+(?:\s*\([^)]*\))?)").unwrap());

// ── Type mapping ─────────────────────────────────────────────────────────────

fn type_category(normalized: &str) -> Option<SqlTypeCategory> {
    match normalized {
        "text" | "varchar" | "char" | "character" | "tinytext" | "mediumtext" | "longtext" => {
            Some(SqlTypeCategory::String)
        }
        "int" | "integer" | "tinyint" | "smallint" | "mediumint" | "bigint" | "serial"
        | "float" | "double" | "real" | "decimal" | "numeric" => Some(SqlTypeCategory::Number),
        "boolean" | "bool" => Some(SqlTypeCategory::Boolean),
        "date" | "datetime" | "timestamp" | "time" | "year" => Some(SqlTypeCategory::Date),
        "json" => Some(SqlTypeCategory::Json),
        "binary" | "varbinary" | "blob" | "tinyblob" | "mediumblob" | "longblob" => {
            Some(SqlTypeCategory::Binary)
        }
        _ => None,
    }
}

/// Resolve a raw MySQL type string into a SqlType.
/// Handles ENUM('a','b'), TINYINT(1) -> Boolean, and standard types.
fn resolve_sql_type(raw: &str) -> SqlType {
    let trimmed = raw.trim();

    // Inline ENUM: ENUM('a', 'b', 'c')
    if let Some(cap) = ENUM_TYPE_RE.captures(trimmed) {
        let values: Vec<String> = ENUM_VAL_RE
            .captures_iter(&cap[1])
            .map(|v| v[1].to_string())
            .collect();
        return SqlType {
            raw: trimmed.to_string(),
            normalized: "enum".to_string(),
            category: SqlTypeCategory::Enum,
            element_type: None,
            enum_name: None,
            enum_values: Some(values),
            json_shape: None,
        };
    }

    // TINYINT(1) -> Boolean
    if TINYINT_BOOL_RE.is_match(trimmed) {
        return SqlType {
            raw: trimmed.to_string(),
            normalized: "tinyint(1)".to_string(),
            category: SqlTypeCategory::Boolean,
            element_type: None,
            enum_name: None,
            enum_values: None,
            json_shape: None,
        };
    }

    // Strip parenthesized size/precision: VARCHAR(255) -> varchar, DECIMAL(10,2) -> decimal
    let base = BASE_TYPE_RE
        .captures(trimmed)
        .map(|c| c[1].to_lowercase())
        .unwrap_or_else(|| trimmed.to_lowercase());

    // Strip trailing UNSIGNED/SIGNED/ZEROFILL from the base if present in rest
    let normalized = base.clone();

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

// ── Schema parsing ───────────────────────────────────────────────────────────

struct ParsedColumn {
    col: ColumnDef,
    is_pk: bool,
    is_unique: bool,
}

fn parse_column_line(line: &str) -> Option<ParsedColumn> {
    let line = line.trim();
    if line.is_empty() || parse_table_constraint(line).is_some() {
        return None;
    }

    let (raw_col_name, after_ident) = read_sql_ident(line, 0)?;
    let col_name = raw_col_name.to_lowercase();
    let after_name = line[after_ident..].trim_start();
    if after_name.is_empty() {
        return None;
    }

    // Extract the type: ENUM(...), TINYINT(1), or simple word with optional (N)
    let (raw_type, rest) = if let Some(cap) = ENUM_COL_RE.captures(after_name) {
        (cap[1].to_string(), &after_name[cap[0].len()..])
    } else if let Some(cap) = COL_TYPE_RE.captures(after_name) {
        (cap[1].to_string(), &after_name[cap[0].len()..])
    } else {
        ("unknown".to_string(), after_name)
    };

    let flags = parse_column_flags(rest);
    let sql_type = resolve_sql_type(&raw_type);

    Some(ParsedColumn {
        col: ColumnDef {
            name: col_name,
            alias: None,
            source_table: None,
            sql_type,
            nullable: !flags.is_not_null,
            has_default: flags.has_default || flags.is_auto_inc || flags.is_generated,
        },
        is_pk: flags.is_pk,
        is_unique: flags.is_unique,
    })
}

fn parse_schema_tables(sql: &str) -> Vec<TableDef> {
    let mut tables = Vec::new();

    for block in extract_create_table_blocks(sql) {
        let mut columns = Vec::new();
        let mut primary_key: Vec<String> = Vec::new();
        let mut unique_constraints: Vec<Vec<String>> = Vec::new();

        for item in split_table_body_items(&block.body) {
            match parse_table_constraint(&item.text) {
                Some(TableConstraint::PrimaryKey(cols)) => {
                    for col in cols {
                        push_unique_pk(&mut primary_key, col);
                    }
                    continue;
                }
                Some(TableConstraint::Unique(cols)) => {
                    push_unique_constraint(&mut unique_constraints, cols);
                    continue;
                }
                Some(TableConstraint::Other) => continue,
                None => {}
            }

            let Some(mut parsed) = parse_column_line(&item.text) else {
                continue;
            };

            if !item.leading_comments.is_empty() {
                apply_column_annotations(&mut parsed.col, &item.leading_comments, &item.text);
            }

            if parsed.is_pk {
                push_unique_pk(&mut primary_key, parsed.col.name.clone());
            }
            if parsed.is_unique {
                push_unique_constraint(&mut unique_constraints, vec![parsed.col.name.clone()]);
            }
            columns.push(parsed.col);
        }

        // PK columns are implicitly NOT NULL
        for col in &mut columns {
            if primary_key.contains(&col.name) {
                col.nullable = false;
            }
        }

        tables.push(TableDef {
            name: block.name,
            columns,
            primary_key,
            unique_constraints,
            kind: RelationKind::Table,
        });
    }

    tables
}

// ── Query parsing ────────────────────────────────────────────────────────────

fn resolve_return_columns(
    sql: &str,
    table: Option<&TableDef>,
    schema_tables: &[TableDef],
    enums: &[EnumDef],
    source_file: &str,
) -> Result<Vec<ColumnDef>> {
    resolve_compound_select_columns(
        sql,
        table,
        schema_tables,
        enums,
        SqlDialect::MySql,
        source_file,
    )
}

// ── Public API ───────────────────────────────────────────────────────────────

pub struct MySqlParser;

impl MySqlParser {
    pub fn new() -> Self {
        Self
    }
}

impl Default for MySqlParser {
    fn default() -> Self {
        Self::new()
    }
}

impl DatabaseParser for MySqlParser {
    fn parse_schema(&self, sql: &str) -> Result<(Vec<TableDef>, Vec<EnumDef>)> {
        // MySQL has no standalone CREATE TYPE ... AS ENUM; enums are inline on columns
        let mut tables = parse_schema_tables(sql);
        let enums = Vec::new();
        resolve_views_into_tables(sql, &mut tables, &enums, SqlDialect::MySql)?;
        Ok((tables, enums))
    }

    fn parse_queries(
        &self,
        sql: &str,
        tables: &[TableDef],
        enums: &[EnumDef],
        source_file: &str,
    ) -> Result<Vec<QueryDef>> {
        let blocks = split_query_blocks(sql);
        let mut queries = Vec::new();

        for block in blocks {
            let rewritten = rewrite_named_params(&block.sql, NamedParamDialect::QuestionMark);
            let block_sql = rewritten.sql;
            let positions = QmarkAndSlicePositions {
                qmark_index_by_pos: rewritten.qmark_index_by_pos,
                indexed_slices: rewritten.indexed_slices,
                all_indices: rewritten.all_indices,
            };
            let param_indices = positions.all_indices.clone();

            let cte_res = resolve_cte_context_for_dialect(
                &block_sql,
                tables,
                enums,
                SqlDialect::MySql,
                source_file,
                false,
            )?;
            let (effective_tables, main_start): (&[TableDef], usize) = match &cte_res {
                Some(res) => (&res.effective_tables, res.main_start),
                None => (tables, 0),
            };
            let main_sql = &block_sql[main_start..];

            let masked_full = mask_sql_string_literals(&block_sql);

            let table = find_from_table_in_sql(main_sql, effective_tables);
            let alias_map = parse_join_clauses(main_sql, effective_tables, source_file).ok();

            let empty_scopes: &[(usize, usize, Vec<TableDef>)] = &[];
            let cte_scopes = cte_res
                .as_ref()
                .map(|r| r.cte_scopes.as_slice())
                .unwrap_or(empty_scopes);
            ensure_query_diagnostics_clean(
                &block.name,
                &block.comments,
                main_sql,
                cte_scopes,
                &block_sql,
                effective_tables,
                &param_indices,
                false,
                source_file,
            )?;

            let mut inferred_cols = HashMap::new();
            if let Some(res) = &cte_res {
                for (start, end, scope_tables) in &res.cte_scopes {
                    let cte_sql = &block_sql[*start..*end];
                    let cte_table = find_from_table_in_sql(cte_sql, scope_tables);
                    let cte_alias_map = parse_join_clauses(cte_sql, scope_tables, source_file).ok();
                    let mut cte_inferred =
                        infer_qmark_param_columns_in_span(&masked_full, *start, *end, &positions);
                    resolve_inferred_param_types(
                        &mut cte_inferred,
                        cte_table,
                        cte_alias_map.as_ref(),
                    );
                    merge_inferred_params(&mut inferred_cols, cte_inferred);
                }
            }
            let main_branches = split_compound_branches(main_sql);
            if main_branches.len() > 1 {
                for branch in &main_branches {
                    let branch_sql = &main_sql[branch.start..branch.end];
                    let branch_table = find_from_table_in_sql(branch_sql, effective_tables);
                    let branch_alias_map =
                        parse_join_clauses(branch_sql, effective_tables, source_file).ok();
                    let mut branch_inferred = infer_qmark_param_columns_in_span(
                        &masked_full,
                        main_start + branch.start,
                        main_start + branch.end,
                        &positions,
                    );
                    resolve_inferred_param_types(
                        &mut branch_inferred,
                        branch_table,
                        branch_alias_map.as_ref(),
                    );
                    merge_inferred_params(&mut inferred_cols, branch_inferred);
                }
            } else {
                let mut main_inferred = infer_qmark_param_columns_in_span(
                    &masked_full,
                    main_start,
                    block_sql.len(),
                    &positions,
                );
                resolve_inferred_param_types(&mut main_inferred, table, alias_map.as_ref());
                merge_inferred_params(&mut inferred_cols, main_inferred);

                for (sub_start, sub_end) in extract_subquery_spans(&masked_full[main_start..]) {
                    let abs_start = main_start + sub_start;
                    let abs_end = main_start + sub_end;
                    let sub_sql = &block_sql[abs_start..abs_end];
                    let sub_table = find_from_table_in_sql(sub_sql, effective_tables);
                    let sub_alias_map =
                        parse_join_clauses(sub_sql, effective_tables, source_file).ok();
                    let mut sub_inferred = infer_qmark_param_columns_in_span(
                        &masked_full,
                        abs_start,
                        abs_end,
                        &positions,
                    );
                    resolve_inferred_param_types(
                        &mut sub_inferred,
                        sub_table,
                        sub_alias_map.as_ref(),
                    );
                    merge_inferred_params(&mut inferred_cols, sub_inferred);
                }
            }

            apply_named_param_meta(&mut inferred_cols, &rewritten.named_meta);
            let params = build_params(
                &block.comments,
                table,
                alias_map.as_ref(),
                param_indices,
                inferred_cols,
            );
            let returns =
                resolve_return_columns(main_sql, table, effective_tables, enums, source_file)?;

            let clean_sql = block_sql
                .trim_end()
                .trim_end_matches(';')
                .trim()
                .to_string();

            queries.push(QueryDef {
                name: block.name,
                command: block.command,
                sql: clean_sql,
                params,
                param_occurrences: rewritten.param_occurrences,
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

    const SCHEMA_SQL: &str = include_str!("../../../../tests/fixtures/mysql_schema.sql");
    const QUERIES_SQL: &str = include_str!("../../../../tests/fixtures/mysql_queries/users.sql");

    #[test]
    fn parses_users_table() {
        let parser = MySqlParser::new();
        let (tables, _) = parser.parse_schema(SCHEMA_SQL).unwrap();
        let users = tables.iter().find(|t| t.name == "users").unwrap();
        assert_eq!(users.columns.len(), 11);
        assert_eq!(users.primary_key, vec!["id"]);
        let id = &users.columns[0];
        assert_eq!(id.sql_type.category, SqlTypeCategory::Number);
        assert!(id.has_default); // AUTO_INCREMENT
    }

    #[test]
    fn parses_inline_enum() {
        let parser = MySqlParser::new();
        let (tables, _) = parser.parse_schema(SCHEMA_SQL).unwrap();
        let users = tables.iter().find(|t| t.name == "users").unwrap();
        let role = users.columns.iter().find(|c| c.name == "role").unwrap();
        assert_eq!(role.sql_type.category, SqlTypeCategory::Enum);
        assert_eq!(
            role.sql_type.enum_values,
            Some(vec!["admin".into(), "user".into(), "guest".into()])
        );
    }

    #[test]
    fn parses_tinyint_as_boolean() {
        let parser = MySqlParser::new();
        let (tables, _) = parser.parse_schema(SCHEMA_SQL).unwrap();
        let users = tables.iter().find(|t| t.name == "users").unwrap();
        let active = users
            .columns
            .iter()
            .find(|c| c.name == "is_active")
            .unwrap();
        assert_eq!(active.sql_type.category, SqlTypeCategory::Boolean);
    }

    #[test]
    fn parses_json_column() {
        let parser = MySqlParser::new();
        let (tables, _) = parser.parse_schema(SCHEMA_SQL).unwrap();
        let users = tables.iter().find(|t| t.name == "users").unwrap();
        let prefs = users
            .columns
            .iter()
            .find(|c| c.name == "preferences")
            .unwrap();
        assert_eq!(prefs.sql_type.category, SqlTypeCategory::Json);
        assert!(prefs.nullable);
    }

    #[test]
    fn parses_blob_as_binary() {
        let parser = MySqlParser::new();
        let (tables, _) = parser.parse_schema(SCHEMA_SQL).unwrap();
        let users = tables.iter().find(|t| t.name == "users").unwrap();
        let avatar = users.columns.iter().find(|c| c.name == "avatar").unwrap();
        assert_eq!(avatar.sql_type.category, SqlTypeCategory::Binary);
    }

    #[test]
    fn parses_generated_column_as_default() {
        let parser = MySqlParser::new();
        let (tables, _) = parser.parse_schema(SCHEMA_SQL).unwrap();
        let users = tables.iter().find(|t| t.name == "users").unwrap();
        let full_name = users
            .columns
            .iter()
            .find(|c| c.name == "full_name")
            .unwrap();
        assert!(full_name.has_default);
    }

    #[test]
    fn parses_posts_table() {
        let parser = MySqlParser::new();
        let (tables, _) = parser.parse_schema(SCHEMA_SQL).unwrap();
        let posts = tables.iter().find(|t| t.name == "posts").unwrap();
        assert_eq!(posts.columns.len(), 6);
    }

    #[test]
    fn parses_query_with_positional_params() {
        let parser = MySqlParser::new();
        let (tables, enums) = parser.parse_schema(SCHEMA_SQL).unwrap();
        let queries = parser
            .parse_queries(QUERIES_SQL, &tables, &enums, "mysql_queries/users.sql")
            .unwrap();
        let get_user = queries.iter().find(|q| q.name == "GetUser").unwrap();
        assert_eq!(get_user.command, QueryCommand::One);
        assert_eq!(get_user.params.len(), 1);
        assert_eq!(get_user.params[0].name, "id");
        assert_eq!(get_user.returns.len(), 11);
    }

    #[test]
    fn parses_insert_params() {
        let parser = MySqlParser::new();
        let (tables, enums) = parser.parse_schema(SCHEMA_SQL).unwrap();
        let queries = parser
            .parse_queries(QUERIES_SQL, &tables, &enums, "mysql_queries/users.sql")
            .unwrap();
        let create = queries.iter().find(|q| q.name == "CreateUser").unwrap();
        assert_eq!(create.command, QueryCommand::Exec);
        assert_eq!(create.params.len(), 3);
    }

    #[test]
    fn parses_param_overrides() {
        let parser = MySqlParser::new();
        let (tables, enums) = parser.parse_schema(SCHEMA_SQL).unwrap();
        let queries = parser
            .parse_queries(QUERIES_SQL, &tables, &enums, "mysql_queries/users.sql")
            .unwrap();
        let dr = queries
            .iter()
            .find(|q| q.name == "ListUsersByDateRange")
            .unwrap();
        assert_eq!(dr.params[0].name, "start_date");
        assert_eq!(dr.params[1].name, "end_date");
    }

    // ── INNER JOIN path tests ────────────────────────────────────────────────

    fn join_schema() -> &'static str {
        "CREATE TABLE users (id INT PRIMARY KEY, name VARCHAR(255) NOT NULL, org_id INT NOT NULL);\n\
         CREATE TABLE orgs (id INT PRIMARY KEY, slug VARCHAR(255) NOT NULL);"
    }

    #[test]
    fn inner_join_resolves_qualified_columns() {
        let parser = MySqlParser::new();
        let (tables, enums) = parser.parse_schema(join_schema()).unwrap();
        let sql = "-- name: GetUserWithOrg :one\nSELECT users.name, orgs.slug FROM users INNER JOIN orgs ON users.org_id = orgs.id WHERE users.id = ?;";
        let queries = parser.parse_queries(sql, &tables, &enums, "q.sql").unwrap();
        assert_eq!(queries[0].returns.len(), 2);
        assert_eq!(queries[0].returns[0].source_table.as_deref(), Some("users"));
        assert_eq!(queries[0].returns[1].source_table.as_deref(), Some("orgs"));
    }

    #[test]
    fn inner_join_rejects_select_star() {
        let parser = MySqlParser::new();
        let (tables, enums) = parser.parse_schema(join_schema()).unwrap();
        let sql =
            "-- name: All :many\nSELECT * FROM users INNER JOIN orgs ON users.org_id = orgs.id;";
        let err = parser
            .parse_queries(sql, &tables, &enums, "q.sql")
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("SELECT * across multi-table JOINs")
        );
    }

    #[test]
    fn outer_joins_and_single_table_qualified_selects_resolve() {
        let parser = MySqlParser::new();
        let (tables, enums) = parser.parse_schema(join_schema()).unwrap();

        let left_sql = "-- name: WithLeft :many\nSELECT u.id AS user_id, o.slug FROM users u LEFT JOIN orgs o ON u.org_id = o.id;";
        let left_q = &parser
            .parse_queries(left_sql, &tables, &enums, "q.sql")
            .unwrap()[0];
        assert!(!left_q.returns[0].nullable);
        assert!(left_q.returns[1].nullable);

        let right_sql = "-- name: WithRight :many\nSELECT u.id AS user_id, o.slug FROM users u RIGHT JOIN orgs o ON u.org_id = o.id;";
        let right_q = &parser
            .parse_queries(right_sql, &tables, &enums, "q.sql")
            .unwrap()[0];
        assert!(right_q.returns[0].nullable);
        assert!(!right_q.returns[1].nullable);

        let single_sql = "-- name: SingleQual :one\nSELECT `u`.`id`, `u`.`name` AS user_name FROM `users` `u` WHERE `u`.`id` = ?;";
        let single_q = &parser
            .parse_queries(single_sql, &tables, &enums, "q.sql")
            .unwrap()[0];
        assert_eq!(single_q.returns.len(), 2);
        assert_eq!(single_q.returns[0].name, "id");
        assert_eq!(single_q.returns[1].alias.as_deref(), Some("user_name"));
        assert_eq!(
            single_q.params[0].sql_type.category,
            SqlTypeCategory::Number
        );
    }

    #[test]
    fn parses_inline_enum_and_json_annotations_with_backticks() {
        let parser = MySqlParser::new();
        let schema = r#"
CREATE TABLE articles (
  id INT AUTO_INCREMENT PRIMARY KEY,
  -- @enum("draft", "published")
  `status` VARCHAR(32) NOT NULL,
  -- @json({ enabled: boolean })
  `settings` JSON
);
"#;
        let (tables, _) = parser.parse_schema(schema).unwrap();
        let status = tables[0]
            .columns
            .iter()
            .find(|c| c.name == "status")
            .unwrap();
        assert_eq!(status.sql_type.category, SqlTypeCategory::Enum);
        assert_eq!(
            status.sql_type.enum_values,
            Some(vec!["draft".to_string(), "published".to_string()])
        );
        let settings = tables[0]
            .columns
            .iter()
            .find(|c| c.name == "settings")
            .unwrap();
        assert!(settings.sql_type.json_shape.is_some());
    }

    #[test]
    fn ignores_qmark_inside_string_literals_and_infers_mixed_insert() {
        let parser = MySqlParser::new();
        let (tables, enums) = parser.parse_schema(SCHEMA_SQL).unwrap();
        let sql = "-- name: FindNonQuestion :many\nSELECT id, name FROM users WHERE bio != 'why?' AND id = ?;\n\n-- name: InsertMixed :exec\nINSERT INTO users (name, role, email) VALUES (?, 'user', ?);";
        let queries = parser.parse_queries(sql, &tables, &enums, "q.sql").unwrap();

        assert_eq!(queries[0].params.len(), 1);
        assert_eq!(queries[0].params[0].name, "id");
        assert_eq!(
            queries[0].params[0].sql_type.category,
            SqlTypeCategory::Number
        );

        assert_eq!(queries[1].params.len(), 2);
        assert_eq!(queries[1].params[0].name, "name");
        assert_eq!(queries[1].params[1].name, "email");
        assert_eq!(
            queries[1].params[1].sql_type.category,
            SqlTypeCategory::String
        );
    }

    #[test]
    fn inner_join_resolves_qualified_where_param_from_joined_table() {
        let parser = MySqlParser::new();
        let (tables, enums) = parser.parse_schema(join_schema()).unwrap();
        let sql = "-- name: FindByOrgSlug :many\nSELECT u.name, o.slug FROM users u INNER JOIN orgs o ON u.org_id = o.id WHERE o.slug = ?;";
        let queries = parser.parse_queries(sql, &tables, &enums, "q.sql").unwrap();
        assert_eq!(queries[0].params.len(), 1);
        assert_eq!(queries[0].params[0].name, "slug");
        assert_eq!(
            queries[0].params[0].sql_type.category,
            SqlTypeCategory::String
        );
    }

    #[test]
    fn cte_infers_columns_and_positional_params_across_scopes() {
        let parser = MySqlParser::new();
        let (tables, enums) = parser.parse_schema(join_schema()).unwrap();
        let sql = r#"
-- name: FindByCte :many
WITH named_users AS (
  SELECT id, name, org_id FROM users WHERE name = ?
)
SELECT nu.id AS user_id, nu.name, o.slug
FROM named_users nu
LEFT JOIN orgs o ON nu.org_id = o.id
WHERE o.slug = ?;
"#;
        let queries = parser.parse_queries(sql, &tables, &enums, "q.sql").unwrap();
        let q = &queries[0];
        assert_eq!(q.returns.len(), 3);
        assert!(!q.returns[0].nullable);
        assert!(q.returns[2].nullable);
        assert_eq!(q.params.len(), 2);
        assert_eq!(q.params[0].name, "name");
        assert_eq!(q.params[0].sql_type.category, SqlTypeCategory::String);
        assert_eq!(q.params[1].name, "slug");
        assert_eq!(q.params[1].sql_type.category, SqlTypeCategory::String);
    }

    #[test]
    fn parses_complex_mysql_ddl_with_table_options_constraints_and_defaults() {
        let parser = MySqlParser::new();
        let schema = r#"
CREATE TABLE IF NOT EXISTS `shop`.`line_items` (
  `tenant_id` BIGINT UNSIGNED NOT NULL,
  `item_id` BIGINT UNSIGNED NOT NULL,
  `code` VARCHAR(64) NOT NULL UNIQUE,
  `price` DECIMAL(10, 2) NOT NULL DEFAULT 0.00 CHECK (`price` >= 0),
  `note` VARCHAR(255) DEFAULT 'a, b (NOT NULL)' CHECK (`note` IS NOT NULL OR `price` > 0),
  `created_at` DATETIME NOT NULL DEFAULT (CURRENT_TIMESTAMP),
  CONSTRAINT `pk_line_items` PRIMARY KEY (`tenant_id`, `item_id`),
  UNIQUE KEY `uq_tenant_code` (`tenant_id`, `code`(32)),
  KEY `idx_created` (`created_at`),
  CONSTRAINT `chk_price` CHECK (`price` <= 100000)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci COMMENT='line items';
"#;
        let (tables, _) = parser.parse_schema(schema).unwrap();
        assert_eq!(tables.len(), 1);
        let t = &tables[0];
        assert_eq!(t.name, "line_items");
        assert_eq!(t.columns.len(), 6);
        assert_eq!(t.primary_key, vec!["tenant_id", "item_id"]);
        assert_eq!(
            t.unique_constraints,
            vec![
                vec!["code".to_string()],
                vec!["tenant_id".to_string(), "code".to_string()],
            ]
        );
        let note = t.columns.iter().find(|c| c.name == "note").unwrap();
        assert!(note.nullable);
        assert!(note.has_default);

        let created = t.columns.iter().find(|c| c.name == "created_at").unwrap();
        assert_eq!(created.sql_type.category, SqlTypeCategory::Date);
        assert!(created.has_default);
        assert!(!created.nullable);
    }

    #[test]
    fn infers_mysql_aggregates_coalesce_cast_exists_and_case() {
        let parser = MySqlParser::new();
        let (tables, enums) = parser.parse_schema(SCHEMA_SQL).unwrap();
        let sql = r#"
-- name: UserMetrics :one
SELECT
  COUNT(*) AS user_count,
  COALESCE(MAX(bio), 'none') AS latest_bio,
  CAST(COUNT(*) AS SIGNED) AS signed_count,
  AVG(id) AS avg_id,
  CASE WHEN COUNT(*) > 0 THEN TRUE ELSE FALSE END AS has_users
FROM users;

-- name: UserExists :one
SELECT EXISTS (SELECT 1 FROM users WHERE id = ?) AS found;
"#;
        let queries = parser.parse_queries(sql, &tables, &enums, "q.sql").unwrap();
        let m = &queries[0];
        assert_eq!(m.returns.len(), 5);
        assert!(!m.returns[0].nullable);
        assert_eq!(m.returns[0].sql_type.normalized, "bigint");
        assert!(!m.returns[1].nullable);
        assert_eq!(m.returns[1].sql_type.category, SqlTypeCategory::String);
        assert!(!m.returns[2].nullable);
        assert_eq!(m.returns[2].sql_type.normalized, "bigint");
        assert!(m.returns[3].nullable);
        assert_eq!(m.returns[3].sql_type.normalized, "double precision");
        assert!(!m.returns[4].nullable);
        assert_eq!(m.returns[4].sql_type.category, SqlTypeCategory::Boolean);

        let ex = &queries[1];
        assert_eq!(ex.returns.len(), 1);
        assert_eq!(ex.returns[0].sql_type.category, SqlTypeCategory::Boolean);
        assert!(!ex.returns[0].nullable);
        assert_eq!(ex.params.len(), 1);
        assert_eq!(ex.params[0].name, "id");
    }

    #[test]
    fn infers_mysql_compound_union_and_branch_params() {
        let parser = MySqlParser::new();
        let (tables, enums) = parser.parse_schema(join_schema()).unwrap();
        let sql = r#"
-- name: CombinedEntities :many
SELECT id, name AS label FROM users WHERE name = ?
UNION ALL
SELECT id, NULL FROM orgs WHERE slug = ?;
"#;
        let queries = parser.parse_queries(sql, &tables, &enums, "q.sql").unwrap();
        let q = &queries[0];
        assert_eq!(q.returns.len(), 2);
        assert!(!q.returns[0].nullable);
        assert_eq!(q.returns[1].alias.as_deref(), Some("label"));
        assert_eq!(q.returns[1].sql_type.category, SqlTypeCategory::String);
        assert!(q.returns[1].nullable);
        assert_eq!(q.params.len(), 2);
        assert_eq!(q.params[0].name, "name");
        assert_eq!(q.params[1].name, "slug");
    }

    #[test]
    fn reports_mysql_query_diagnostics() {
        let parser = MySqlParser::new();
        let (tables, enums) = parser.parse_schema(join_schema()).unwrap();

        let err = parser
            .parse_queries(
                "-- name: BadJoin :many\nSELECT id, o.slug FROM users u JOIN orgs o ON u.org_id = o.id;",
                &tables,
                &enums,
                "q.sql",
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("[ambiguous_column]"), "{err}");

        let err = parser
            .parse_queries(
                "-- name: BadOverride :one\n-- @param $2 ghost\nSELECT id FROM users WHERE id = ?;",
                &tables,
                &enums,
                "q.sql",
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("[parameter_gap]"), "{err}");
    }

    #[test]
    fn infers_mysql_window_functions_and_scalar_subqueries() {
        let parser = MySqlParser::new();
        let (tables, enums) = parser.parse_schema(join_schema()).unwrap();
        let sql = r#"
-- name: RankedUsersWithOrg :many
SELECT
  u.id,
  ROW_NUMBER() OVER (PARTITION BY u.org_id ORDER BY u.id) AS rn,
  DENSE_RANK() OVER (ORDER BY u.id) AS drk,
  LAG(u.name) OVER (PARTITION BY u.org_id ORDER BY u.id) AS prev_name,
  FIRST_VALUE(u.name) OVER (PARTITION BY u.org_id ORDER BY u.id) AS first_name,
  (SELECT o.slug FROM orgs o WHERE o.id = u.org_id LIMIT 1) AS org_slug,
  (SELECT COUNT(*) FROM orgs o WHERE o.slug = ?) AS matching_orgs
FROM users u
WHERE u.org_id = ?;
"#;
        let queries = parser.parse_queries(sql, &tables, &enums, "q.sql").unwrap();
        let q = &queries[0];
        assert_eq!(q.returns.len(), 7);
        assert_eq!(q.returns[1].sql_type.normalized, "bigint");
        assert!(!q.returns[1].nullable);
        assert_eq!(q.returns[2].sql_type.normalized, "bigint");
        assert!(!q.returns[2].nullable);
        assert_eq!(q.returns[3].sql_type.category, SqlTypeCategory::String);
        assert!(q.returns[3].nullable);
        assert_eq!(q.returns[4].sql_type.category, SqlTypeCategory::String);
        assert!(!q.returns[4].nullable);
        assert_eq!(q.returns[5].sql_type.category, SqlTypeCategory::String);
        assert!(q.returns[5].nullable);
        assert_eq!(q.returns[6].sql_type.normalized, "bigint");
        assert!(!q.returns[6].nullable);
        assert_eq!(q.params.len(), 2);
        assert_eq!(q.params[0].name, "slug");
        assert_eq!(q.params[0].sql_type.category, SqlTypeCategory::String);
        assert_eq!(q.params[1].name, "org_id");
        assert_eq!(q.params[1].sql_type.category, SqlTypeCategory::Number);
    }

    #[test]
    fn infers_mysql_upsert_on_duplicate_key_update_and_multi_row_values() {
        let parser = MySqlParser::new();
        let (tables, enums) = parser.parse_schema(SCHEMA_SQL).unwrap();
        let sql = r#"
-- name: UpsertUser :execresult
INSERT INTO users (name, email, bio)
VALUES (?, ?, ?)
ON DUPLICATE KEY UPDATE
  name = VALUES(name),
  bio = COALESCE(?, bio),
  is_active = ?;

-- name: UpsertUserWithAlias :exec
INSERT INTO users (name, email)
VALUES (?, ?) AS new_user
ON DUPLICATE KEY UPDATE
  name = new_user.name,
  bio = ?;

-- name: BulkInsertTwoUsers :exec
INSERT IGNORE INTO users (name, email)
VALUES (?, ?), (?, ?);
"#;
        let queries = parser.parse_queries(sql, &tables, &enums, "q.sql").unwrap();
        assert_eq!(queries.len(), 3);

        let upsert = &queries[0];
        assert_eq!(upsert.command, QueryCommand::ExecResult);
        assert_eq!(upsert.params.len(), 5);
        assert_eq!(upsert.params[0].name, "name");
        assert_eq!(upsert.params[1].name, "email");
        assert_eq!(upsert.params[2].name, "bio_1");
        assert_eq!(upsert.params[3].name, "bio_2");
        assert_eq!(upsert.params[3].sql_type.category, SqlTypeCategory::String);
        assert_eq!(upsert.params[4].name, "is_active");
        assert_eq!(upsert.params[4].sql_type.category, SqlTypeCategory::Boolean);

        let with_alias = &queries[1];
        assert_eq!(with_alias.params.len(), 3);
        assert_eq!(with_alias.params[0].name, "name");
        assert_eq!(with_alias.params[1].name, "email");
        assert_eq!(with_alias.params[2].name, "bio");
        assert_eq!(
            with_alias.params[2].sql_type.category,
            SqlTypeCategory::String
        );

        let multi = &queries[2];
        assert_eq!(multi.params.len(), 4);
        assert_eq!(multi.params[0].name, "name_1");
        assert_eq!(multi.params[1].name, "email_1");
        assert_eq!(multi.params[2].name, "name_2");
        assert_eq!(multi.params[3].name, "email_2");
    }

    #[test]
    fn infers_mysql_sqlc_slice_with_positional_qmarks() {
        let parser = MySqlParser::new();
        let (tables, enums) = parser.parse_schema(SCHEMA_SQL).unwrap();
        let sql = r#"
-- name: FindByRoleAndIds :many
SELECT id, name FROM users
WHERE role = ? AND id IN (sqlc.slice('ids'));
"#;
        let queries = parser.parse_queries(sql, &tables, &enums, "q.sql").unwrap();
        let q = &queries[0];
        assert_eq!(q.params.len(), 2);
        assert_eq!(q.params[0].index, 1);
        assert_eq!(q.params[0].name, "role");
        assert!(!q.params[0].is_slice);
        assert_eq!(q.params[0].sql_type.category, SqlTypeCategory::Enum);
        assert_eq!(q.params[1].index, 2);
        assert_eq!(q.params[1].name, "ids");
        assert!(q.params[1].is_slice);
        assert!(q.params[1].sql_type.element_type.is_some());
    }

    #[test]
    fn resolves_and_deduplicates_named_params_in_mysql() {
        let parser = MySqlParser::new();
        let (tables, enums) = parser.parse_schema(SCHEMA_SQL).unwrap();
        let sql = r#"
-- name: SearchUsers :many
SELECT id, name FROM users
WHERE (sqlc.narg('email') IS NULL OR email = @email)
  AND is_active = sqlc.arg('active');
"#;
        let queries = parser.parse_queries(sql, &tables, &enums, "q.sql").unwrap();
        let q = &queries[0];
        assert_eq!(
            q.sql,
            "SELECT id, name FROM users WHERE (? IS NULL OR email = ?) AND is_active = ?"
        );
        assert_eq!(q.param_occurrences, vec![1, 1, 2]);
        assert_eq!(q.params.len(), 2);
        assert_eq!(q.params[0].index, 1);
        assert_eq!(q.params[0].name, "email");
        assert!(q.params[0].nullable);
        assert_eq!(q.params[0].sql_type.category, SqlTypeCategory::String);
        assert_eq!(q.params[1].index, 2);
        assert_eq!(q.params[1].name, "active");
        assert!(!q.params[1].nullable);
        assert_eq!(q.params[1].sql_type.category, SqlTypeCategory::Boolean);
    }
}
