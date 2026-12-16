use std::path::Path;

use crate::error::Result;
use crate::generator::keywords::{
    escape_rust_ident, escape_rust_param_ident, rust_ident_needs_rename,
};
use crate::generator::placeholders::{
    PositionalPlaceholderStyle, SqlToken, query_has_slice_params, rewrite_positional_placeholders,
    tokenize_query_params,
};
use crate::generator::rust_lang::common::{
    owned_param_type_for_def, param_type_for_def, row_field_type_with_overrides,
};
use crate::generator::{DriverGenerator, GeneratedFile};
use crate::ir::{Overrides, QueryCommand, QueryDef, SqlcxIR};
use crate::utils::{escape_string, pascal_case, snake_case};

/// sqlx supports multiple database backends through a single API shape.
/// We parameterize the Rust sqlx generator on which backend is targeted
/// — only the pool type and the query placeholder style differ.
#[derive(Debug, Clone, Copy)]
pub enum SqlxBackend {
    Postgres,
    MySql,
    Sqlite,
}

impl SqlxBackend {
    fn pool_type(self) -> &'static str {
        match self {
            SqlxBackend::Postgres => "sqlx::PgPool",
            SqlxBackend::MySql => "sqlx::MySqlPool",
            SqlxBackend::Sqlite => "sqlx::SqlitePool",
        }
    }

    fn db_type(self) -> &'static str {
        match self {
            SqlxBackend::Postgres => "sqlx::Postgres",
            SqlxBackend::MySql => "sqlx::MySql",
            SqlxBackend::Sqlite => "sqlx::Sqlite",
        }
    }

    /// Rewrite Postgres `$N` placeholders to the form this backend expects.
    /// Returns `(rewritten_sql, occurrence_indices)` where `occurrence_indices`
    /// is empty for Postgres (no rewrite, bind order = unique-index order)
    /// and for MySQL/SQLite is the sequence of `$N` *as they appeared in
    /// document order*. Callers use it to emit `.bind(...)` in the correct
    /// positional order, which matters for two cases:
    /// - Reused: `WHERE x = $1 OR y = $1` becomes `? ? ` (two placeholders,
    ///   both bind to params[index=1]).
    /// - Out-of-order: `WHERE b = $2 AND a = $1` becomes `? ?` where the
    ///   first `?` binds params[index=2] and the second binds params[index=1].
    fn rewrite_placeholders(self, sql: &str) -> (String, Vec<u32>) {
        match self {
            SqlxBackend::Postgres => (sql.to_string(), Vec::new()),
            SqlxBackend::MySql | SqlxBackend::Sqlite => {
                rewrite_positional_placeholders(sql, PositionalPlaceholderStyle::QuestionMark)
            }
        }
    }
}

pub struct SqlxGenerator {
    backend: SqlxBackend,
}

impl SqlxGenerator {
    pub fn postgres() -> Self {
        Self {
            backend: SqlxBackend::Postgres,
        }
    }

    pub fn mysql() -> Self {
        Self {
            backend: SqlxBackend::MySql,
        }
    }

    pub fn sqlite() -> Self {
        Self {
            backend: SqlxBackend::Sqlite,
        }
    }
}

impl Default for SqlxGenerator {
    fn default() -> Self {
        Self::postgres()
    }
}

// ── Per-query generators ──────────────────────────────────────────────────────

fn generate_row_struct(query: &QueryDef, overrides: &Overrides) -> String {
    if query.returns.is_empty() {
        return String::new();
    }
    let type_name = format!("{}Row", pascal_case(&query.name));
    let fields: Vec<String> = query
        .returns
        .iter()
        .map(|col| {
            let raw_name = col.alias.as_deref().unwrap_or(&col.name);
            let field_name = escape_rust_ident(raw_name);
            let field_type = row_field_type_with_overrides(col, overrides);
            if rust_ident_needs_rename(raw_name) {
                let escaped_raw = escape_string(raw_name);
                format!(
                    "    #[sqlx(rename = \"{escaped_raw}\")]\n    pub {field_name}: {field_type},"
                )
            } else {
                format!("    pub {field_name}: {field_type},")
            }
        })
        .collect();

    format!(
        "#[derive(Debug, Clone, sqlx::FromRow)]\npub struct {} {{\n{}\n}}",
        type_name,
        fields.join("\n")
    )
}

fn generate_result_struct(query: &QueryDef) -> String {
    let type_name = format!("{}Result", pascal_case(&query.name));
    format!(
        "#[derive(Debug, Clone)]\npub struct {} {{\n    pub rows_affected: u64,\n}}",
        type_name
    )
}

fn generate_batch_params_struct(query: &QueryDef, overrides: &Overrides) -> Option<String> {
    if query.params.is_empty() {
        return None;
    }
    let type_name = format!("{}Params", pascal_case(&query.name));
    let fields: Vec<String> = query
        .params
        .iter()
        .map(|p| {
            let field_name = escape_rust_ident(&p.name);
            let field_type = owned_param_type_for_def(p, overrides);
            format!("    pub {field_name}: {field_type},")
        })
        .collect();
    Some(format!(
        "#[derive(Debug, Clone)]\npub struct {} {{\n{}\n}}",
        type_name,
        fields.join("\n")
    ))
}

fn generate_query_function(
    backend: SqlxBackend,
    query: &QueryDef,
    overrides: &Overrides,
) -> String {
    let raw_fn_name = snake_case(&query.name);
    let fn_name = escape_rust_ident(&raw_fn_name);
    let sql_const_name = format!("{}_SQL", raw_fn_name.to_uppercase());

    let has_slices = query_has_slice_params(&query.params);
    let mut parts: Vec<String> = Vec::new();

    // SQL constant: omitted for dynamic slice queries, otherwise placeholder style depends on backend.
    let (rewritten_sql, mut occurrence_indices) = if has_slices {
        (String::new(), Vec::new())
    } else {
        backend.rewrite_placeholders(&query.sql)
    };
    if !has_slices
        && !query.param_occurrences.is_empty()
        && query.param_occurrences.len() == occurrence_indices.len()
    {
        occurrence_indices = query.param_occurrences.clone();
    }
    if !has_slices {
        parts.push(format!(
            "pub const {}: &str = {:?};",
            sql_const_name, rewritten_sql
        ));
    }

    // Row struct (for :one and :many)
    let row_struct = generate_row_struct(query, overrides);
    if !row_struct.is_empty() {
        parts.push(row_struct);
    }

    // Result struct (for :execresult)
    if query.command == QueryCommand::ExecResult {
        parts.push(generate_result_struct(query));
    }

    // Batch exec path
    if query.command == QueryCommand::BatchExec {
        let item_type = if let Some(params_struct) = generate_batch_params_struct(query, overrides)
        {
            parts.push(params_struct);
            format!("{}Params", pascal_case(&query.name))
        } else {
            "()".to_string()
        };
        let batch_binds: String = if occurrence_indices.is_empty() {
            query
                .params
                .iter()
                .map(|p| format!("\n            .bind(&item.{})", escape_rust_ident(&p.name)))
                .collect()
        } else {
            occurrence_indices
                .iter()
                .map(|idx| {
                    let field_name = query
                        .params
                        .iter()
                        .find(|p| p.index == *idx)
                        .map(|p| escape_rust_ident(&p.name))
                        .unwrap_or_else(|| "unknown".to_string());
                    format!("\n            .bind(&item.{field_name})")
                })
                .collect()
        };
        let loop_var = if query.params.is_empty() { "_" } else { "item" };
        let body = format!(
            "    for {loop_var} in batch {{\n        sqlx::query({sql_const_name}){batch_binds}\n            .execute(pool)\n            .await?;\n    }}\n    Ok(())"
        );
        parts.push(format!(
            "pub async fn {fn_name}(pool: &{}, batch: &[{item_type}]) -> Result<(), sqlx::Error> {{\n{body}\n}}",
            backend.pool_type()
        ));
        return parts.join("\n\n");
    }

    // Function params: pool type depends on backend.
    let mut params_sig = format!("pool: &{}", backend.pool_type());
    for p in &query.params {
        let pname = escape_rust_param_ident(&p.name, "pool");
        let ptype = param_type_for_def(p, overrides);
        params_sig.push_str(&format!(", {pname}: {ptype}"));
    }

    // Dynamic QueryBuilder path when sqlc.slice(...) parameters are present
    if has_slices {
        let tokens = tokenize_query_params(query);
        let mut scalar_counts: std::collections::HashMap<u32, usize> =
            std::collections::HashMap::new();
        for tok in &tokens {
            if let SqlToken::ScalarParam(idx) = tok {
                *scalar_counts.entry(*idx).or_insert(0) += 1;
            }
        }
        let mut qb_lines = vec![format!(
            "    let mut qb: sqlx::QueryBuilder<{}> = sqlx::QueryBuilder::new(\"\");",
            backend.db_type()
        )];
        for tok in tokens {
            match tok {
                SqlToken::Literal(lit) => {
                    qb_lines.push(format!("    qb.push({lit:?});"));
                }
                SqlToken::ScalarParam(idx) => {
                    let pname = query
                        .params
                        .iter()
                        .find(|p| p.index == idx)
                        .map(|p| escape_rust_param_ident(&p.name, "pool"))
                        .unwrap_or_else(|| "unknown".to_string());
                    let expr = if scalar_counts.get(&idx).copied().unwrap_or(0) > 1 {
                        format!("{pname}.clone()")
                    } else {
                        pname
                    };
                    qb_lines.push(format!("    qb.push_bind({expr});"));
                }
                SqlToken::SliceParam { index, .. } => {
                    let pname = query
                        .params
                        .iter()
                        .find(|p| p.index == index)
                        .map(|p| escape_rust_param_ident(&p.name, "pool"))
                        .unwrap_or_else(|| "unknown".to_string());
                    qb_lines.push("    {".to_string());
                    qb_lines.push("        let mut separated = qb.separated(\", \");".to_string());
                    qb_lines.push(format!("        for v in {pname} {{"));
                    qb_lines.push("            separated.push_bind(v);".to_string());
                    qb_lines.push("        }".to_string());
                    qb_lines.push("    }".to_string());
                }
            }
        }
        let prefix = qb_lines.join("\n");
        let (return_type, exec_tail) = match query.command {
            QueryCommand::One => {
                let type_name = format!("{}Row", pascal_case(&query.name));
                (
                    format!("Result<Option<{}>, sqlx::Error>", type_name),
                    format!("    qb.build_query_as::<{type_name}>().fetch_optional(pool).await"),
                )
            }
            QueryCommand::Many => {
                let type_name = format!("{}Row", pascal_case(&query.name));
                (
                    format!("Result<Vec<{}>, sqlx::Error>", type_name),
                    format!("    qb.build_query_as::<{type_name}>().fetch_all(pool).await"),
                )
            }
            QueryCommand::Exec => (
                "Result<(), sqlx::Error>".to_string(),
                "    qb.build().execute(pool).await.map(|_| ())".to_string(),
            ),
            QueryCommand::ExecResult => {
                let result_type = format!("{}Result", pascal_case(&query.name));
                (
                    format!("Result<{}, sqlx::Error>", result_type),
                    format!(
                        "    let result = qb.build().execute(pool).await?;\n    Ok({result_type} {{ rows_affected: result.rows_affected() }})"
                    ),
                )
            }
            QueryCommand::BatchExec => unreachable!("handled above"),
        };
        parts.push(format!(
            "pub async fn {}({}) -> {} {{\n{}\n{}\n}}",
            fn_name, params_sig, return_type, prefix, exec_tail
        ));
        return parts.join("\n\n");
    }

    // Bind calls. For Postgres, bind once per unique param (sqlx + Postgres
    // dedupe $N on the server side). For MySQL/SQLite, bind once per
    // placeholder occurrence in SQL order — reused or out-of-order $N in
    // the source Postgres SQL still produce correct behavior against the
    // rewritten `?` positional form.
    //
    // Non-Copy types (e.g. serde_json::Value for JSON columns, Vec<i32> for
    // array columns) would fail to compile if any use moved the owned value
    // because subsequent uses would access a moved-from binding. For any
    // param index that appears more than once in occurrence_indices we
    // emit `.bind(name.clone())` on EVERY use — this keeps the original
    // owned value intact across every bind call. Params that appear once
    // just move/copy as before. `.clone()` on Copy types (i32, &str) is
    // a no-op.
    let binds: String = if occurrence_indices.is_empty() {
        query
            .params
            .iter()
            .map(|p| {
                format!(
                    "\n        .bind({})",
                    escape_rust_param_ident(&p.name, "pool")
                )
            })
            .collect()
    } else {
        let reused: std::collections::HashSet<u32> = {
            let mut once = std::collections::HashSet::new();
            let mut dup = std::collections::HashSet::new();
            for idx in &occurrence_indices {
                if !once.insert(*idx) {
                    dup.insert(*idx);
                }
            }
            dup
        };
        occurrence_indices
            .iter()
            .map(|idx| {
                let param_name = query
                    .params
                    .iter()
                    .find(|p| p.index == *idx)
                    .map(|p| escape_rust_param_ident(&p.name, "pool"))
                    .unwrap_or_else(|| "unknown".to_string());
                let expr = if reused.contains(idx) {
                    format!("{param_name}.clone()")
                } else {
                    param_name
                };
                format!("\n        .bind({expr})")
            })
            .collect()
    };

    // Function body based on command
    let (return_type, body) = match query.command {
        QueryCommand::One => {
            let type_name = format!("{}Row", pascal_case(&query.name));
            (
                format!("Result<Option<{}>, sqlx::Error>", type_name),
                format!(
                    "    sqlx::query_as::<_, {}>({}){}
        .fetch_optional(pool)
        .await",
                    type_name, sql_const_name, binds
                ),
            )
        }
        QueryCommand::Many => {
            let type_name = format!("{}Row", pascal_case(&query.name));
            (
                format!("Result<Vec<{}>, sqlx::Error>", type_name),
                format!(
                    "    sqlx::query_as::<_, {}>({}){}
        .fetch_all(pool)
        .await",
                    type_name, sql_const_name, binds
                ),
            )
        }
        QueryCommand::Exec => (
            "Result<(), sqlx::Error>".to_string(),
            format!(
                "    sqlx::query({}){}
        .execute(pool)
        .await
        .map(|_| ())",
                sql_const_name, binds
            ),
        ),
        QueryCommand::ExecResult => {
            let result_type = format!("{}Result", pascal_case(&query.name));
            (
                format!("Result<{}, sqlx::Error>", result_type),
                format!(
                    "    let result = sqlx::query({}){}
        .execute(pool)
        .await?;
    Ok({} {{ rows_affected: result.rows_affected() }})",
                    sql_const_name, binds, result_type
                ),
            )
        }
        QueryCommand::BatchExec => unreachable!("handled above"),
    };

    parts.push(format!(
        "pub async fn {}({}) -> {} {{\n{}\n}}",
        fn_name, params_sig, return_type, body
    ));

    parts.join("\n\n")
}

// ── Public API ────────────────────────────────────────────────────────────────

impl SqlxGenerator {
    /// Generate the client.rs file content.
    pub fn generate_client(&self) -> String {
        "// Code generated by sqlcx. DO NOT EDIT.\n\n\
         // This module uses sqlx for database access.\n\
         // Pass a &sqlx::PgPool, &sqlx::MySqlPool, or &sqlx::SqlitePool\n\
         // to the query functions below."
            .to_string()
    }

    /// Generate all typed query functions for a set of queries.
    pub fn generate_query_functions(&self, queries: &[QueryDef]) -> String {
        self.generate_query_functions_with_overrides(queries, &Overrides::new())
    }

    /// Generate all typed query functions applying custom type overrides.
    pub fn generate_query_functions_with_overrides(
        &self,
        queries: &[QueryDef],
        overrides: &Overrides,
    ) -> String {
        let header = "// Code generated by sqlcx. DO NOT EDIT.\n\nuse sqlx;";
        let functions: Vec<String> = queries
            .iter()
            .map(|q| generate_query_function(self.backend, q, overrides))
            .collect();
        if functions.is_empty() {
            return format!("{header}\n");
        }
        format!("{header}\n\n{}", functions.join("\n\n"))
    }
}

impl DriverGenerator for SqlxGenerator {
    fn generate(&self, ir: &SqlcxIR) -> Result<Vec<GeneratedFile>> {
        self.generate_with_overrides(ir, &Overrides::new())
    }

    fn generate_with_overrides(
        &self,
        ir: &SqlcxIR,
        overrides: &Overrides,
    ) -> Result<Vec<GeneratedFile>> {
        let mut files = Vec::new();

        // client.rs
        files.push(GeneratedFile {
            path: "client.rs".to_string(),
            content: self.generate_client(),
        });

        // Group queries by source_file -> one _queries.rs per file
        let mut grouped: std::collections::BTreeMap<String, Vec<&QueryDef>> =
            std::collections::BTreeMap::new();
        for query in &ir.queries {
            grouped
                .entry(query.source_file.clone())
                .or_default()
                .push(query);
        }
        for (source_file, queries) in &grouped {
            let basename = Path::new(source_file)
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy();
            let owned: Vec<QueryDef> = queries.iter().map(|q| (*q).clone()).collect();
            files.push(GeneratedFile {
                path: format!("{}_queries.rs", basename),
                content: self.generate_query_functions_with_overrides(&owned, overrides),
            });
        }

        Ok(files)
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::generator::rust_lang::common::param_type;
    use crate::ir::*;
    use crate::parser::DatabaseParser;
    use crate::parser::postgres::PostgresParser;

    fn parse_fixture_ir() -> SqlcxIR {
        let schema_sql = include_str!("../../../../../tests/fixtures/schema.sql");
        let queries_sql = include_str!("../../../../../tests/fixtures/queries/users.sql");
        let parser = PostgresParser::new();
        let (tables, enums) = parser.parse_schema(schema_sql).unwrap();
        let queries = parser
            .parse_queries(queries_sql, &tables, &enums, "queries/users.sql")
            .unwrap();
        SqlcxIR {
            tables,
            queries,
            enums,
        }
    }

    #[test]
    fn generates_client_file() {
        let gen_ = SqlxGenerator::postgres();
        let content = gen_.generate_client();
        assert!(content.contains("sqlx"));
        assert!(content.contains("DO NOT EDIT"));
        insta::assert_snapshot!("sqlx_client", content);
    }

    #[test]
    fn generates_query_functions() {
        let ir = parse_fixture_ir();
        let gen_ = SqlxGenerator::postgres();
        let content = gen_.generate_query_functions(&ir.queries);
        assert!(content.contains("pub async fn get_user"));
        assert!(content.contains("pub struct GetUserRow"));
        assert!(content.contains("GET_USER_SQL"));
        assert!(content.contains("pub async fn list_users"));
        assert!(content.contains("pub async fn create_user"));
        assert!(content.contains("pub async fn delete_user"));
        assert!(content.contains("DeleteUserResult"));
        assert!(content.contains("pool: &sqlx::PgPool"));
        insta::assert_snapshot!("sqlx_queries", content);
    }

    #[test]
    fn mysql_backend_rewrites_placeholders_and_uses_mysqlpool() {
        let ir = parse_fixture_ir();
        let gen_ = SqlxGenerator::mysql();
        let content = gen_.generate_query_functions(&ir.queries);
        assert!(content.contains("pool: &sqlx::MySqlPool"));
        assert!(!content.contains("pool: &sqlx::PgPool"));
        // The fixture query `SELECT * FROM users WHERE id = $1` must get `?`.
        assert!(content.contains("WHERE id = ?"));
        assert!(!content.contains("WHERE id = $1"));
        insta::assert_snapshot!("sqlx_mysql_queries", content);
    }

    #[test]
    fn sqlite_backend_rewrites_placeholders_and_uses_sqlitepool() {
        let ir = parse_fixture_ir();
        let gen_ = SqlxGenerator::sqlite();
        let content = gen_.generate_query_functions(&ir.queries);
        assert!(content.contains("pool: &sqlx::SqlitePool"));
        assert!(!content.contains("pool: &sqlx::PgPool"));
        assert!(content.contains("WHERE id = ?"));
        insta::assert_snapshot!("sqlx_sqlite_queries", content);
    }

    #[test]
    fn placeholder_rewrite_preserves_nonparam_dollars() {
        // The parser must only eat $N, not bare $ not followed by digits.
        let (sql, idx) =
            SqlxBackend::MySql.rewrite_placeholders("SELECT '$foo' FROM x WHERE a = $1");
        assert_eq!(sql, "SELECT '$foo' FROM x WHERE a = ?");
        assert_eq!(idx, vec![1]);

        let (sql, idx) =
            SqlxBackend::Postgres.rewrite_placeholders("SELECT '$foo' FROM x WHERE a = $1");
        assert_eq!(sql, "SELECT '$foo' FROM x WHERE a = $1");
        assert!(idx.is_empty()); // Postgres keeps native $N, no occurrence indices needed.
    }

    #[test]
    fn rewrite_tracks_occurrence_indices_for_reused_params() {
        // `WHERE x = $1 OR y = $1` must produce two `?` placeholders AND
        // report [1, 1] so the bind chain binds params[idx=1] twice.
        let (sql, idx) = SqlxBackend::MySql.rewrite_placeholders("WHERE x = $1 OR y = $1");
        assert_eq!(sql, "WHERE x = ? OR y = ?");
        assert_eq!(idx, vec![1, 1]);
    }

    #[test]
    fn rewrite_tracks_occurrence_indices_for_out_of_order_params() {
        // `WHERE b = $2 AND a = $1` must report [2, 1] so the bind chain
        // binds params[idx=2] first, then params[idx=1].
        let (sql, idx) = SqlxBackend::Sqlite.rewrite_placeholders("WHERE b = $2 AND a = $1");
        assert_eq!(sql, "WHERE b = ? AND a = ?");
        assert_eq!(idx, vec![2, 1]);
    }

    #[test]
    fn reused_param_in_mysql_body_clones_every_use() {
        // Synthesize a QueryDef that reuses $1 twice. The MySQL bind chain
        // must emit .bind(q.clone()) on EVERY use — cloning only the
        // second would try to clone an already-moved value, which is a
        // compile error for non-Copy types.
        let query = QueryDef {
            name: "SearchUsers".to_string(),
            command: QueryCommand::Many,
            sql: "SELECT * FROM users WHERE name ILIKE $1 OR email ILIKE $1".to_string(),
            params: vec![ParamDef {
                index: 1,
                name: "q".to_string(),
                sql_type: SqlType {
                    raw: "text".to_string(),
                    normalized: "text".to_string(),
                    category: SqlTypeCategory::String,
                    element_type: None,
                    enum_name: None,
                    enum_values: None,
                    json_shape: None,
                },
                is_slice: false,
                nullable: false,
            }],
            param_occurrences: vec![],
            returns: vec![],
            source_file: "q.sql".to_string(),
        };
        let out = generate_query_function(SqlxBackend::MySql, &query, &Overrides::new());
        // Both binds use .clone() -- the owned `q` is never moved during binding.
        let clone_count = out.matches(".bind(q.clone())").count();
        assert_eq!(clone_count, 2, "expected two .bind(q.clone()), got: {out}");
        // Postgres path never clones -- it binds once per unique $N.
        let out = generate_query_function(SqlxBackend::Postgres, &query, &Overrides::new());
        assert!(out.contains(".bind(q)"));
        assert!(!out.contains(".bind(q.clone())"));
    }

    #[test]
    fn single_use_param_does_not_clone() {
        // Regression: params that appear exactly once must still move/copy,
        // not clone. Otherwise we'd needlessly clone Copy types and force
        // users to write Clone-impls for types that are only bound once.
        let query = QueryDef {
            name: "GetOne".to_string(),
            command: QueryCommand::One,
            sql: "SELECT * FROM t WHERE id = $1".to_string(),
            params: vec![ParamDef {
                index: 1,
                name: "id".to_string(),
                sql_type: SqlType {
                    raw: "integer".to_string(),
                    normalized: "integer".to_string(),
                    category: SqlTypeCategory::Number,
                    element_type: None,
                    enum_name: None,
                    enum_values: None,
                    json_shape: None,
                },
                is_slice: false,
                nullable: false,
            }],
            param_occurrences: vec![],
            returns: vec![],
            source_file: "q.sql".to_string(),
        };
        let out = generate_query_function(SqlxBackend::MySql, &query, &Overrides::new());
        assert!(out.contains(".bind(id)"));
        assert!(!out.contains(".bind(id.clone())"));
    }

    #[test]
    fn rewrite_preserves_dollar_n_inside_string_literals() {
        // `$1` inside a single-quoted string is literal text — must not be
        // rewritten, otherwise generated code would bind too many values.
        let (sql, idx) =
            SqlxBackend::MySql.rewrite_placeholders("SELECT '$1' FROM users WHERE id = $1");
        assert_eq!(sql, "SELECT '$1' FROM users WHERE id = ?");
        assert_eq!(idx, vec![1]);

        // SQL escaped single quotes `''` stay inside the string.
        let (sql, idx) =
            SqlxBackend::MySql.rewrite_placeholders("SELECT 'O''Brien $1' FROM x WHERE id = $1");
        assert_eq!(sql, "SELECT 'O''Brien $1' FROM x WHERE id = ?");
        assert_eq!(idx, vec![1]);
    }

    #[test]
    fn snake_case_conversion() {
        assert_eq!(snake_case("GetUser"), "get_user");
        assert_eq!(snake_case("get_user"), "get_user");
        assert_eq!(snake_case("ListUsers"), "list_users");
        assert_eq!(snake_case("CreateUser"), "create_user");
    }

    #[test]
    fn param_type_uses_references_for_strings() {
        let sql_type = SqlType {
            raw: "text".to_string(),
            normalized: "text".to_string(),
            category: SqlTypeCategory::String,
            element_type: None,
            enum_name: None,
            enum_values: None,
            json_shape: None,
        };
        assert_eq!(param_type(&sql_type), "&str");
    }

    #[test]
    fn param_type_keeps_primitives_by_value() {
        let sql_type = SqlType {
            raw: "integer".to_string(),
            normalized: "integer".to_string(),
            category: SqlTypeCategory::Number,
            element_type: None,
            enum_name: None,
            enum_values: None,
            json_shape: None,
        };
        assert_eq!(param_type(&sql_type), "i32");
    }

    #[test]
    fn query_functions_honor_custom_type_overrides() {
        let parser = PostgresParser::new();
        let (tables, enums) = parser
            .parse_schema(
                "CREATE TABLE tokens (id UUID PRIMARY KEY, expires_at TIMESTAMP NOT NULL);",
            )
            .unwrap();
        let queries = parser
            .parse_queries(
                "-- name: GetToken :one\nSELECT id, expires_at FROM tokens WHERE id = $1;",
                &tables,
                &enums,
                "queries/tokens.sql",
            )
            .unwrap();
        let mut overrides = Overrides::new();
        overrides.insert("uuid".to_string(), "uuid::Uuid".to_string());
        overrides.insert("timestamp".to_string(), "string".to_string());

        let content =
            SqlxGenerator::postgres().generate_query_functions_with_overrides(&queries, &overrides);
        assert!(content.contains("pub id: uuid::Uuid,"));
        assert!(content.contains("pub expires_at: String,"));
        assert!(content.contains("pub async fn get_token(pool: &sqlx::PgPool, id: uuid::Uuid)"));
    }
}
