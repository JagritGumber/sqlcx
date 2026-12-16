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
    resolve_inferred_param_types, resolve_returning_columns_in_sql, split_query_blocks,
};

// ── Static regex patterns ────────────────────────────────────────────────────

static BASE_TYPE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^(\w+)").unwrap());

static COL_TYPE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(\w+(?:\s*\([^)]*\))?)").unwrap());

static SQLITE_CONSTRAINT_KW_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:CONSTRAINT|PRIMARY|NOT|NULL|UNIQUE|CHECK|DEFAULT|COLLATE|REFERENCES|GENERATED)\b",
    )
    .unwrap()
});

// -- Type mapping --------------------------------------------------------

fn type_category(normalized: &str) -> SqlTypeCategory {
    match normalized {
        "integer" | "int" | "tinyint" | "smallint" | "mediumint" | "bigint" => {
            SqlTypeCategory::Number
        }
        "real" | "double" | "float" | "decimal" | "numeric" => SqlTypeCategory::Number,
        "text" | "varchar" | "char" | "character" | "clob" | "nchar" | "nvarchar" => {
            SqlTypeCategory::String
        }
        "blob" => SqlTypeCategory::Binary,
        "boolean" | "bool" => SqlTypeCategory::Boolean,
        "datetime" | "timestamp" | "date" | "time" => SqlTypeCategory::Date,
        "json" => SqlTypeCategory::Json,
        _ => SqlTypeCategory::Unknown,
    }
}

fn resolve_sql_type(raw: &str) -> SqlType {
    let trimmed = raw.trim();

    // Strip parenthesized size/precision: VARCHAR(255) -> varchar
    let normalized = BASE_TYPE_RE
        .captures(trimmed)
        .map(|c| c[1].to_lowercase())
        .unwrap_or_else(|| trimmed.to_lowercase());

    let category = type_category(&normalized);

    SqlType {
        raw: trimmed.to_string(),
        normalized,
        category,
        element_type: None,
        enum_name: None,
        enum_values: None,
        json_shape: None,
    }
}

// -- Schema parsing ------------------------------------------------------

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

    // Extract the type (unless the column is untyped and starts directly with a constraint keyword).
    let (raw_type, rest) = if SQLITE_CONSTRAINT_KW_RE.is_match(after_name) {
        ("blob".to_string(), after_name)
    } else if let Some(cap) = COL_TYPE_RE.captures(after_name) {
        (cap[1].to_string(), &after_name[cap[0].len()..])
    } else {
        ("blob".to_string(), after_name)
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

// -- Query parsing -------------------------------------------------------

fn resolve_return_columns(
    sql: &str,
    table: Option<&TableDef>,
    schema_tables: &[TableDef],
    enums: &[EnumDef],
    source_file: &str,
) -> Result<Vec<ColumnDef>> {
    if let Some(returning) = resolve_returning_columns_in_sql(
        sql,
        table,
        schema_tables,
        enums,
        SqlDialect::Sqlite,
        source_file,
    )? {
        return Ok(returning);
    }

    resolve_compound_select_columns(
        sql,
        table,
        schema_tables,
        enums,
        SqlDialect::Sqlite,
        source_file,
    )
}

// -- Public API ----------------------------------------------------------

pub struct SqliteParser;

impl SqliteParser {
    pub fn new() -> Self {
        Self
    }
}

impl Default for SqliteParser {
    fn default() -> Self {
        Self::new()
    }
}

impl DatabaseParser for SqliteParser {
    fn parse_schema(&self, sql: &str) -> Result<(Vec<TableDef>, Vec<EnumDef>)> {
        // SQLite has no standalone ENUM types
        let mut tables = parse_schema_tables(sql);
        let enums = Vec::new();
        resolve_views_into_tables(sql, &mut tables, &enums, SqlDialect::Sqlite)?;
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
                SqlDialect::Sqlite,
                source_file,
                true,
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

// -- Tests ---------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::{QueryCommand, SqlTypeCategory};
    use crate::parser::DatabaseParser;

    const SCHEMA_SQL: &str = include_str!("../../../../tests/fixtures/sqlite_schema.sql");
    const QUERIES_SQL: &str = include_str!("../../../../tests/fixtures/sqlite_queries/users.sql");

    #[test]
    fn parses_users_table() {
        let parser = SqliteParser::new();
        let (tables, _) = parser.parse_schema(SCHEMA_SQL).unwrap();
        let users = tables.iter().find(|t| t.name == "users").unwrap();
        assert_eq!(users.columns.len(), 10);
        assert_eq!(users.primary_key, vec!["id"]);
        let id = &users.columns[0];
        assert_eq!(id.sql_type.category, SqlTypeCategory::Number);
        assert!(id.has_default); // AUTOINCREMENT
    }

    #[test]
    fn parses_text_as_string() {
        let parser = SqliteParser::new();
        let (tables, _) = parser.parse_schema(SCHEMA_SQL).unwrap();
        let users = tables.iter().find(|t| t.name == "users").unwrap();
        let name = users.columns.iter().find(|c| c.name == "name").unwrap();
        assert_eq!(name.sql_type.category, SqlTypeCategory::String);
    }

    #[test]
    fn parses_boolean_convention() {
        let parser = SqliteParser::new();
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
    fn parses_datetime_convention() {
        let parser = SqliteParser::new();
        let (tables, _) = parser.parse_schema(SCHEMA_SQL).unwrap();
        let users = tables.iter().find(|t| t.name == "users").unwrap();
        let created = users
            .columns
            .iter()
            .find(|c| c.name == "created_at")
            .unwrap();
        assert_eq!(created.sql_type.category, SqlTypeCategory::Date);
    }

    #[test]
    fn parses_blob_as_binary() {
        let parser = SqliteParser::new();
        let (tables, _) = parser.parse_schema(SCHEMA_SQL).unwrap();
        let users = tables.iter().find(|t| t.name == "users").unwrap();
        let avatar = users.columns.iter().find(|c| c.name == "avatar").unwrap();
        assert_eq!(avatar.sql_type.category, SqlTypeCategory::Binary);
    }

    #[test]
    fn parses_nullable_columns() {
        let parser = SqliteParser::new();
        let (tables, _) = parser.parse_schema(SCHEMA_SQL).unwrap();
        let users = tables.iter().find(|t| t.name == "users").unwrap();
        let bio = users.columns.iter().find(|c| c.name == "bio").unwrap();
        assert!(bio.nullable);
        let name = users.columns.iter().find(|c| c.name == "name").unwrap();
        assert!(!name.nullable);
    }

    #[test]
    fn parses_posts_table() {
        let parser = SqliteParser::new();
        let (tables, _) = parser.parse_schema(SCHEMA_SQL).unwrap();
        let posts = tables.iter().find(|t| t.name == "posts").unwrap();
        assert_eq!(posts.columns.len(), 6);
    }

    #[test]
    fn no_enums_in_sqlite() {
        let parser = SqliteParser::new();
        let (_, enums) = parser.parse_schema(SCHEMA_SQL).unwrap();
        assert!(enums.is_empty());
    }

    #[test]
    fn parses_get_user_query() {
        let parser = SqliteParser::new();
        let (tables, enums) = parser.parse_schema(SCHEMA_SQL).unwrap();
        let queries = parser
            .parse_queries(QUERIES_SQL, &tables, &enums, "sqlite_queries/users.sql")
            .unwrap();
        let get_user = queries.iter().find(|q| q.name == "GetUser").unwrap();
        assert_eq!(get_user.command, QueryCommand::One);
        assert_eq!(get_user.params.len(), 1);
        assert_eq!(get_user.params[0].name, "id");
        assert_eq!(get_user.returns.len(), 10);
    }

    #[test]
    fn parses_insert_params() {
        let parser = SqliteParser::new();
        let (tables, enums) = parser.parse_schema(SCHEMA_SQL).unwrap();
        let queries = parser
            .parse_queries(QUERIES_SQL, &tables, &enums, "sqlite_queries/users.sql")
            .unwrap();
        let create = queries.iter().find(|q| q.name == "CreateUser").unwrap();
        assert_eq!(create.command, QueryCommand::Exec);
        assert_eq!(create.params.len(), 3);
    }

    #[test]
    fn parses_param_overrides() {
        let parser = SqliteParser::new();
        let (tables, enums) = parser.parse_schema(SCHEMA_SQL).unwrap();
        let queries = parser
            .parse_queries(QUERIES_SQL, &tables, &enums, "sqlite_queries/users.sql")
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
        "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL, org_id INTEGER NOT NULL);\n\
         CREATE TABLE orgs (id INTEGER PRIMARY KEY, slug TEXT NOT NULL);"
    }

    #[test]
    fn inner_join_resolves_qualified_columns() {
        let parser = SqliteParser::new();
        let (tables, enums) = parser.parse_schema(join_schema()).unwrap();
        let sql = "-- name: GetUserWithOrg :one\nSELECT users.name, orgs.slug FROM users INNER JOIN orgs ON users.org_id = orgs.id WHERE users.id = ?;";
        let queries = parser.parse_queries(sql, &tables, &enums, "q.sql").unwrap();
        assert_eq!(queries[0].returns.len(), 2);
        assert_eq!(queries[0].returns[0].source_table.as_deref(), Some("users"));
        assert_eq!(queries[0].returns[1].source_table.as_deref(), Some("orgs"));
    }

    #[test]
    fn inner_join_rejects_select_star() {
        let parser = SqliteParser::new();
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
        let parser = SqliteParser::new();
        let (tables, enums) = parser.parse_schema(join_schema()).unwrap();

        let left_sql = "-- name: WithLeft :many\nSELECT u.id AS user_id, o.slug FROM users u LEFT OUTER JOIN orgs o ON u.org_id = o.id;";
        let left_q = &parser
            .parse_queries(left_sql, &tables, &enums, "q.sql")
            .unwrap()[0];
        assert!(!left_q.returns[0].nullable);
        assert!(left_q.returns[1].nullable);

        let full_sql = "-- name: WithFull :many\nSELECT u.id AS user_id, o.slug FROM users u FULL JOIN orgs o ON u.org_id = o.id;";
        let full_q = &parser
            .parse_queries(full_sql, &tables, &enums, "q.sql")
            .unwrap()[0];
        assert!(full_q.returns[0].nullable);
        assert!(full_q.returns[1].nullable);

        let single_sql = "-- name: SingleQual :one\nSELECT [u].[id], \"u\".\"name\" AS user_name FROM [users] [u] WHERE [u].[id] = ?;";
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
    fn parses_inline_enum_and_json_annotations() {
        let parser = SqliteParser::new();
        let schema = r#"
CREATE TABLE tasks (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  -- @enum("todo", "doing", "done")
  "state" TEXT NOT NULL,
  -- @json({ labels: string[] })
  [payload] JSON
);
"#;
        let (tables, _) = parser.parse_schema(schema).unwrap();
        let state = tables[0]
            .columns
            .iter()
            .find(|c| c.name == "state")
            .unwrap();
        assert_eq!(state.sql_type.category, SqlTypeCategory::Enum);
        assert_eq!(
            state.sql_type.enum_values,
            Some(vec![
                "todo".to_string(),
                "doing".to_string(),
                "done".to_string()
            ])
        );
        let payload = tables[0]
            .columns
            .iter()
            .find(|c| c.name == "payload")
            .unwrap();
        assert!(payload.sql_type.json_shape.is_some());
    }

    #[test]
    fn ignores_qmark_inside_string_literals_and_infers_mixed_insert() {
        let parser = SqliteParser::new();
        let (tables, enums) = parser.parse_schema(SCHEMA_SQL).unwrap();
        let sql = "-- name: FindNonQuestion :many\nSELECT id, name FROM users WHERE bio != 'really?' AND id = ?;\n\n-- name: InsertMixed :exec\nINSERT INTO users (name, is_active, email) VALUES (?, 1, ?);";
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
    }

    #[test]
    fn inner_join_resolves_qualified_where_param_from_joined_table() {
        let parser = SqliteParser::new();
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
        let parser = SqliteParser::new();
        let (tables, enums) = parser.parse_schema(join_schema()).unwrap();
        let sql = r#"
-- name: FindByCte :many
WITH org_filter AS (
  SELECT id, slug FROM orgs WHERE slug = ?
)
SELECT u.id AS user_id, u.name, f.slug
FROM users u
LEFT JOIN org_filter f ON u.org_id = f.id
WHERE u.name = ?;
"#;
        let queries = parser.parse_queries(sql, &tables, &enums, "q.sql").unwrap();
        let q = &queries[0];
        assert_eq!(q.returns.len(), 3);
        assert!(!q.returns[0].nullable);
        assert!(q.returns[2].nullable);
        assert_eq!(q.params.len(), 2);
        assert_eq!(q.params[0].name, "slug");
        assert_eq!(q.params[0].sql_type.category, SqlTypeCategory::String);
        assert_eq!(q.params[1].name, "name");
        assert_eq!(q.params[1].sql_type.category, SqlTypeCategory::String);
    }

    #[test]
    fn parses_complex_sqlite_ddl_with_strict_quoted_idents_and_constraints() {
        let parser = SqliteParser::new();
        let schema = r#"
CREATE TABLE IF NOT EXISTS "audit_events" (
  [tenant_id] INTEGER NOT NULL,
  "seq" INTEGER NOT NULL,
  `event_key` TEXT NOT NULL UNIQUE CHECK (length(`event_key`) > 0),
  "note" TEXT DEFAULT 'a, b (NOT NULL)' CHECK ("note" IS NOT NULL OR [tenant_id] > 0),
  "created_at" DATETIME NOT NULL DEFAULT (datetime('now')),
  "summary" TEXT GENERATED ALWAYS AS (`event_key` || ':ok') STORED,
  CONSTRAINT [pk_audit] PRIMARY KEY ([tenant_id], "seq"),
  CONSTRAINT "uq_tenant_key" UNIQUE ([tenant_id], `event_key`),
  CHECK ("seq" >= 0)
) STRICT, WITHOUT ROWID;
"#;
        let (tables, _) = parser.parse_schema(schema).unwrap();
        assert_eq!(tables.len(), 1);
        let t = &tables[0];
        assert_eq!(t.name, "audit_events");
        assert_eq!(t.columns.len(), 6);
        assert_eq!(t.primary_key, vec!["tenant_id", "seq"]);
        assert_eq!(
            t.unique_constraints,
            vec![
                vec!["event_key".to_string()],
                vec!["tenant_id".to_string(), "event_key".to_string()],
            ]
        );
        let note = t.columns.iter().find(|c| c.name == "note").unwrap();
        assert!(note.nullable);
        assert!(note.has_default);

        let created = t.columns.iter().find(|c| c.name == "created_at").unwrap();
        assert_eq!(created.sql_type.category, SqlTypeCategory::Date);
        assert!(created.has_default);
        assert!(!created.nullable);

        let summary = t.columns.iter().find(|c| c.name == "summary").unwrap();
        assert!(summary.has_default);
    }

    #[test]
    fn infers_sqlite_aggregates_coalesce_cast_exists_and_case() {
        let parser = SqliteParser::new();
        let (tables, enums) = parser.parse_schema(SCHEMA_SQL).unwrap();
        let sql = r#"
-- name: UserMetrics :one
SELECT
  COUNT(*) AS user_count,
  SUM(id) AS sum_ids,
  COALESCE(MIN(bio), 'empty') AS min_bio,
  CAST(AVG(id) AS REAL) AS avg_real,
  CASE WHEN COUNT(*) > 0 THEN 'ok' END AS status_opt
FROM users;

-- name: UserExists :one
SELECT EXISTS (SELECT 1 FROM users WHERE id = ?) AS found;
"#;
        let queries = parser.parse_queries(sql, &tables, &enums, "q.sql").unwrap();
        let m = &queries[0];
        assert_eq!(m.returns.len(), 5);
        assert!(!m.returns[0].nullable);
        assert_eq!(m.returns[0].sql_type.normalized, "bigint");
        assert!(m.returns[1].nullable);
        assert_eq!(m.returns[1].sql_type.normalized, "bigint");
        assert!(!m.returns[2].nullable);
        assert_eq!(m.returns[2].sql_type.category, SqlTypeCategory::String);
        assert!(m.returns[3].nullable);
        assert_eq!(m.returns[3].sql_type.normalized, "real");
        assert!(m.returns[4].nullable);
        assert_eq!(m.returns[4].sql_type.category, SqlTypeCategory::String);

        let ex = &queries[1];
        assert_eq!(ex.returns.len(), 1);
        assert_eq!(ex.returns[0].sql_type.category, SqlTypeCategory::Boolean);
        assert!(!ex.returns[0].nullable);
        assert_eq!(ex.params.len(), 1);
        assert_eq!(ex.params[0].name, "id");
    }

    #[test]
    fn infers_sqlite_compound_union_except_and_branch_params() {
        let parser = SqliteParser::new();
        let (tables, enums) = parser.parse_schema(join_schema()).unwrap();
        let sql = r#"
-- name: CombinedEntities :many
SELECT id, name AS label FROM users WHERE name = ?
UNION
SELECT id, slug FROM orgs WHERE slug = ?;

-- name: RemainingNames :many
SELECT name FROM users
EXCEPT
SELECT slug FROM orgs;
"#;
        let queries = parser.parse_queries(sql, &tables, &enums, "q.sql").unwrap();
        assert_eq!(queries.len(), 2);

        let q = &queries[0];
        assert_eq!(q.returns.len(), 2);
        assert!(!q.returns[0].nullable);
        assert_eq!(q.returns[1].alias.as_deref(), Some("label"));
        assert!(!q.returns[1].nullable);
        assert_eq!(q.params.len(), 2);
        assert_eq!(q.params[0].name, "name");
        assert_eq!(q.params[1].name, "slug");

        let diff = &queries[1];
        assert_eq!(diff.returns.len(), 1);
        assert_eq!(diff.returns[0].name, "name");
    }

    #[test]
    fn reports_sqlite_query_diagnostics() {
        let parser = SqliteParser::new();
        let (tables, enums) = parser.parse_schema(join_schema()).unwrap();

        let err = parser
            .parse_queries(
                "-- name: MissingTable :many\nSELECT id FROM no_such_table;",
                &tables,
                &enums,
                "q.sql",
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("[unresolved_table]"), "{err}");

        let err = parser
            .parse_queries(
                "-- name: BadInsert :exec\nINSERT INTO users (name, nonexistent) VALUES (?, ?);",
                &tables,
                &enums,
                "q.sql",
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("[unknown_column]"), "{err}");
    }

    #[test]
    fn infers_sqlite_window_functions_and_scalar_subqueries() {
        let parser = SqliteParser::new();
        let (tables, enums) = parser.parse_schema(join_schema()).unwrap();
        let sql = r#"
-- name: RankedUsersWithOrg :many
SELECT
  u.id,
  RANK() OVER (PARTITION BY u.org_id ORDER BY u.id) AS rk,
  LEAD(u.name, 1, 'end') OVER (PARTITION BY u.org_id ORDER BY u.id) AS next_name,
  LAST_VALUE(u.name) OVER (PARTITION BY u.org_id ORDER BY u.id) AS last_name,
  (SELECT o.slug FROM orgs o WHERE o.id = u.org_id LIMIT 1) AS org_slug,
  (SELECT COUNT(*) FROM orgs o WHERE o.slug = ?) AS matching_orgs
FROM users u
WHERE u.org_id = ?;
"#;
        let queries = parser.parse_queries(sql, &tables, &enums, "q.sql").unwrap();
        let q = &queries[0];
        assert_eq!(q.returns.len(), 6);
        assert_eq!(q.returns[1].sql_type.normalized, "bigint");
        assert!(!q.returns[1].nullable);
        assert_eq!(q.returns[2].sql_type.category, SqlTypeCategory::String);
        assert!(!q.returns[2].nullable);
        assert_eq!(q.returns[3].sql_type.category, SqlTypeCategory::String);
        assert!(!q.returns[3].nullable);
        assert_eq!(q.returns[4].sql_type.category, SqlTypeCategory::String);
        assert!(q.returns[4].nullable);
        assert_eq!(q.returns[5].sql_type.normalized, "bigint");
        assert!(!q.returns[5].nullable);
        assert_eq!(q.params.len(), 2);
        assert_eq!(q.params[0].name, "slug");
        assert_eq!(q.params[0].sql_type.category, SqlTypeCategory::String);
        assert_eq!(q.params[1].name, "org_id");
        assert_eq!(q.params[1].sql_type.category, SqlTypeCategory::Number);
    }

    #[test]
    fn infers_sqlite_upsert_on_conflict_do_update_and_do_nothing_returning() {
        let parser = SqliteParser::new();
        let (tables, enums) = parser.parse_schema(SCHEMA_SQL).unwrap();
        let sql = r#"
-- name: UpsertUser :one
INSERT INTO users (name, email, bio)
VALUES (?, ?, ?)
ON CONFLICT (email)
DO UPDATE SET
  name = excluded.name,
  bio = COALESCE(?, users.bio)
WHERE users.is_active = ?
RETURNING id, email, name;

-- name: InsertUserIfAbsent :one
INSERT INTO users (name, email)
VALUES (?, ?)
ON CONFLICT (email) DO NOTHING
RETURNING *;

-- name: ReplaceUser :exec
INSERT OR REPLACE INTO users (name, email) VALUES (?, ?);
"#;
        let queries = parser.parse_queries(sql, &tables, &enums, "q.sql").unwrap();
        assert_eq!(queries.len(), 3);

        let upsert = &queries[0];
        assert_eq!(upsert.params.len(), 5);
        assert_eq!(upsert.params[0].name, "name");
        assert_eq!(upsert.params[1].name, "email");
        assert_eq!(upsert.params[2].name, "bio_1");
        assert_eq!(upsert.params[3].name, "bio_2");
        assert_eq!(upsert.params[3].sql_type.category, SqlTypeCategory::String);
        assert_eq!(upsert.params[4].name, "is_active");
        assert_eq!(upsert.params[4].sql_type.category, SqlTypeCategory::Boolean);
        assert_eq!(upsert.returns.len(), 3);
        assert_eq!(upsert.returns[0].name, "id");
        assert_eq!(upsert.returns[1].name, "email");
        assert_eq!(upsert.returns[2].name, "name");

        let ignore = &queries[1];
        assert_eq!(ignore.params.len(), 2);
        assert_eq!(ignore.returns.len(), 10);

        let replace = &queries[2];
        assert_eq!(replace.params.len(), 2);
        assert_eq!(replace.params[0].name, "name");
        assert_eq!(replace.params[1].name, "email");
    }

    #[test]
    fn infers_sqlite_sqlc_slice_with_positional_qmarks() {
        let parser = SqliteParser::new();
        let (tables, enums) = parser.parse_schema(SCHEMA_SQL).unwrap();
        let sql = r#"
-- name: FindByIdsAndActive :many
SELECT id, name FROM users
WHERE id IN (sqlc.slice('ids')) AND is_active = ?;
"#;
        let queries = parser.parse_queries(sql, &tables, &enums, "q.sql").unwrap();
        let q = &queries[0];
        assert_eq!(q.params.len(), 2);
        assert_eq!(q.params[0].index, 1);
        assert_eq!(q.params[0].name, "ids");
        assert!(q.params[0].is_slice);
        assert!(q.params[0].sql_type.element_type.is_some());
        assert_eq!(q.params[1].index, 2);
        assert_eq!(q.params[1].name, "is_active");
        assert!(!q.params[1].is_slice);
        assert_eq!(q.params[1].sql_type.category, SqlTypeCategory::Boolean);
    }

    #[test]
    fn resolves_and_deduplicates_named_params_in_sqlite() {
        let parser = SqliteParser::new();
        let (tables, enums) = parser.parse_schema(SCHEMA_SQL).unwrap();
        let sql = r#"
-- name: FilterUsers :many
SELECT id, name FROM users
WHERE (sqlc.narg('email') IS NULL OR email = sqlc.narg('email'))
  AND bio = sqlc.arg('bio')
  AND is_active = @active;
"#;
        let queries = parser.parse_queries(sql, &tables, &enums, "q.sql").unwrap();
        let q = &queries[0];
        assert_eq!(
            q.sql,
            "SELECT id, name FROM users WHERE (? IS NULL OR email = ?) AND bio = ? AND is_active = ?"
        );
        assert_eq!(q.param_occurrences, vec![1, 1, 2, 3]);
        assert_eq!(q.params.len(), 3);
        assert_eq!(q.params[0].name, "email");
        assert!(q.params[0].nullable);
        assert_eq!(q.params[0].sql_type.category, SqlTypeCategory::String);
        assert_eq!(q.params[1].name, "bio");
        assert!(!q.params[1].nullable);
        assert_eq!(q.params[1].sql_type.category, SqlTypeCategory::String);
        assert_eq!(q.params[2].name, "active");
        assert!(!q.params[2].nullable);
        assert_eq!(q.params[2].sql_type.category, SqlTypeCategory::Boolean);
    }
}
