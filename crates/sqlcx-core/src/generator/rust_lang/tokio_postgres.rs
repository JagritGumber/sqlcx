// tokio-postgres driver generator for Rust

use std::path::Path;

use crate::error::Result;
use crate::generator::keywords::{escape_rust_ident, escape_rust_param_ident};
use crate::generator::placeholders::{SqlToken, query_has_slice_params, tokenize_sql_params};
use crate::generator::rust_lang::common::{
    param_type_with_overrides, row_field_type_with_overrides, rust_type_with_overrides,
};
use crate::generator::{DriverGenerator, GeneratedFile};
use crate::ir::{Overrides, QueryCommand, QueryDef, SqlcxIR};
use crate::utils::{pascal_case, snake_case};

pub struct TokioPostgresGenerator;

fn generate_row_struct(query: &QueryDef, overrides: &Overrides) -> String {
    if query.returns.is_empty() {
        return String::new();
    }
    let type_name = format!("{}Row", pascal_case(&query.name));
    let fields: Vec<String> = query
        .returns
        .iter()
        .map(|col| {
            let field_name = escape_rust_ident(col.alias.as_deref().unwrap_or(&col.name));
            format!(
                "    pub {}: {},",
                field_name,
                row_field_type_with_overrides(col, overrides)
            )
        })
        .collect();
    format!(
        "#[derive(Debug, Clone)]\npub struct {} {{\n{}\n}}",
        type_name,
        fields.join("\n")
    )
}

fn generate_row_from_impl(query: &QueryDef) -> String {
    if query.returns.is_empty() {
        return String::new();
    }
    let type_name = format!("{}Row", pascal_case(&query.name));
    let field_mappings: Vec<String> = query
        .returns
        .iter()
        .enumerate()
        .map(|(i, col)| {
            let field_name = escape_rust_ident(col.alias.as_deref().unwrap_or(&col.name));
            format!("            {}: row.get({}),", field_name, i)
        })
        .collect();
    format!(
        "impl {} {{\n    fn from_row(row: &tokio_postgres::Row) -> Self {{\n        Self {{\n{}\n        }}\n    }}\n}}",
        type_name,
        field_mappings.join("\n")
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
            let field_type = rust_type_with_overrides(&p.sql_type, overrides);
            format!("    pub {field_name}: {field_type},")
        })
        .collect();
    Some(format!(
        "#[derive(Debug, Clone)]\npub struct {} {{\n{}\n}}",
        type_name,
        fields.join("\n")
    ))
}

fn generate_query_function(query: &QueryDef, overrides: &Overrides) -> String {
    let raw_fn_name = snake_case(&query.name);
    let fn_name = escape_rust_ident(&raw_fn_name);
    let sql_const_name = format!("{}_SQL", raw_fn_name.to_uppercase());

    let has_slices = query_has_slice_params(&query.params);
    let mut parts: Vec<String> = Vec::new();

    if !has_slices {
        parts.push(format!(
            "pub const {}: &str = {:?};",
            sql_const_name, query.sql
        ));
    }

    let row_struct = generate_row_struct(query, overrides);
    if !row_struct.is_empty() {
        parts.push(row_struct);
        parts.push(generate_row_from_impl(query));
    }

    if query.command == QueryCommand::BatchExec {
        let item_type = if let Some(params_struct) = generate_batch_params_struct(query, overrides)
        {
            parts.push(params_struct);
            format!("{}Params", pascal_case(&query.name))
        } else {
            "()".to_string()
        };
        let batch_array = if query.params.is_empty() {
            "&[]".to_string()
        } else {
            let args: Vec<String> = query
                .params
                .iter()
                .map(|p| format!("&item.{}", escape_rust_ident(&p.name)))
                .collect();
            format!("&[{}]", args.join(", "))
        };
        let loop_var = if query.params.is_empty() { "_" } else { "item" };
        let body = format!(
            "    for {loop_var} in batch {{\n        client.execute({sql_const_name}, {batch_array}).await?;\n    }}\n    Ok(())"
        );
        parts.push(format!(
            "pub async fn {fn_name}(client: &tokio_postgres::Client, batch: &[{item_type}]) -> std::result::Result<(), tokio_postgres::Error> {{\n{body}\n}}"
        ));
        return parts.join("\n\n");
    }

    let mut params_sig = String::from("client: &tokio_postgres::Client");
    for p in &query.params {
        let pname = escape_rust_param_ident(&p.name, "client");
        let ptype = param_type_with_overrides(&p.sql_type, overrides);
        params_sig.push_str(&format!(", {pname}: {ptype}"));
    }

    let (sql_expr, params_array, preamble) = if has_slices {
        let tokens = tokenize_sql_params(&query.sql, &query.params);
        let mut lines = vec![
            "    let mut sql = String::new();".to_string(),
            "    let mut args: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = Vec::new();"
                .to_string(),
        ];
        for tok in tokens {
            match tok {
                SqlToken::Literal(lit) => {
                    lines.push(format!("    sql.push_str({lit:?});"));
                }
                SqlToken::ScalarParam(idx) => {
                    let pname = query
                        .params
                        .iter()
                        .find(|p| p.index == idx)
                        .map(|p| escape_rust_param_ident(&p.name, "client"))
                        .unwrap_or_else(|| "unknown".to_string());
                    lines.push(format!("    args.push(&{pname});"));
                    lines.push("    sql.push_str(&format!(\"${}\", args.len()));".to_string());
                }
                SqlToken::SliceParam { index, .. } => {
                    let pname = query
                        .params
                        .iter()
                        .find(|p| p.index == index)
                        .map(|p| escape_rust_param_ident(&p.name, "client"))
                        .unwrap_or_else(|| "unknown".to_string());
                    lines.push(format!("    for (idx, v) in {pname}.iter().enumerate() {{"));
                    lines.push("        if idx > 0 {".to_string());
                    lines.push("            sql.push_str(\", \");".to_string());
                    lines.push("        }".to_string());
                    lines.push("        args.push(v);".to_string());
                    lines.push("        sql.push_str(&format!(\"${}\", args.len()));".to_string());
                    lines.push("    }".to_string());
                }
            }
        }
        (
            "&sql".to_string(),
            "&args".to_string(),
            format!("{}\n", lines.join("\n")),
        )
    } else {
        let params_array = if query.params.is_empty() {
            "&[]".to_string()
        } else {
            let args: Vec<String> = query
                .params
                .iter()
                .map(|p| format!("&{}", escape_rust_param_ident(&p.name, "client")))
                .collect();
            format!("&[{}]", args.join(", "))
        };
        (sql_const_name.clone(), params_array, String::new())
    };

    let (return_type, body) = match query.command {
        QueryCommand::One => {
            let type_name = format!("{}Row", pascal_case(&query.name));
            (
                format!(
                    "std::result::Result<Option<{}>, tokio_postgres::Error>",
                    type_name
                ),
                format!(
                    "{preamble}    let row = client.query_opt({}, {}).await?;\n    Ok(row.map(|r| {}::from_row(&r)))",
                    sql_expr, params_array, type_name
                ),
            )
        }
        QueryCommand::Many => {
            let type_name = format!("{}Row", pascal_case(&query.name));
            (
                format!(
                    "std::result::Result<Vec<{}>, tokio_postgres::Error>",
                    type_name
                ),
                format!(
                    "{preamble}    let rows = client.query({}, {}).await?;\n    Ok(rows.iter().map(|r| {}::from_row(r)).collect())",
                    sql_expr, params_array, type_name
                ),
            )
        }
        QueryCommand::Exec => (
            "std::result::Result<(), tokio_postgres::Error>".to_string(),
            format!(
                "{preamble}    client.execute({}, {}).await?;\n    Ok(())",
                sql_expr, params_array
            ),
        ),
        QueryCommand::ExecResult => (
            "std::result::Result<u64, tokio_postgres::Error>".to_string(),
            format!(
                "{preamble}    let count = client.execute({}, {}).await?;\n    Ok(count)",
                sql_expr, params_array
            ),
        ),
        QueryCommand::BatchExec => unreachable!("handled above"),
    };

    parts.push(format!(
        "pub async fn {}({}) -> {} {{\n{}\n}}",
        fn_name, params_sig, return_type, body
    ));

    parts.join("\n\n")
}

impl TokioPostgresGenerator {
    pub fn generate_client(&self) -> String {
        "// Code generated by sqlcx. DO NOT EDIT.\n\n\
         // This module uses tokio-postgres for database access.\n\
         // Pass a &tokio_postgres::Client to the query functions below."
            .to_string()
    }

    pub fn generate_query_functions(&self, queries: &[QueryDef]) -> String {
        self.generate_query_functions_with_overrides(queries, &Overrides::new())
    }

    pub fn generate_query_functions_with_overrides(
        &self,
        queries: &[QueryDef],
        overrides: &Overrides,
    ) -> String {
        let header = "// Code generated by sqlcx. DO NOT EDIT.";
        let functions: Vec<String> = queries
            .iter()
            .map(|q| generate_query_function(q, overrides))
            .collect();
        if functions.is_empty() {
            return format!("{header}\n");
        }
        format!("{header}\n\n{}", functions.join("\n\n"))
    }
}

impl DriverGenerator for TokioPostgresGenerator {
    fn generate(&self, ir: &SqlcxIR) -> Result<Vec<GeneratedFile>> {
        self.generate_with_overrides(ir, &Overrides::new())
    }

    fn generate_with_overrides(
        &self,
        ir: &SqlcxIR,
        overrides: &Overrides,
    ) -> Result<Vec<GeneratedFile>> {
        let mut files = Vec::new();

        files.push(GeneratedFile {
            path: "client.rs".to_string(),
            content: self.generate_client(),
        });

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

#[cfg(test)]
mod tests {
    use super::*;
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
        let gen_ = TokioPostgresGenerator;
        let content = gen_.generate_client();
        assert!(content.contains("tokio-postgres"));
        assert!(content.contains("DO NOT EDIT"));
        insta::assert_snapshot!("tokio_postgres_client", content);
    }

    #[test]
    fn generates_query_functions() {
        let ir = parse_fixture_ir();
        let gen_ = TokioPostgresGenerator;
        let content = gen_.generate_query_functions(&ir.queries);
        assert!(content.contains("pub async fn get_user"));
        assert!(content.contains("pub struct GetUserRow"));
        assert!(content.contains("query_opt"));
        assert!(content.contains("from_row"));
        insta::assert_snapshot!("tokio_postgres_queries", content);
    }

    #[test]
    fn tokio_postgres_honors_custom_type_overrides() {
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
            TokioPostgresGenerator.generate_query_functions_with_overrides(&queries, &overrides);
        assert!(content.contains("pub id: uuid::Uuid,"));
        assert!(content.contains("pub expires_at: String,"));
        assert!(content.contains("client: &tokio_postgres::Client, id: uuid::Uuid"));
    }
}
