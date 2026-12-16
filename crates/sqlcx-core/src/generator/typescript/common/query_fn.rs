// Shared TS query-function generator. Per-driver divergence flows through
// `TsDriverShape`: imports, connection type/name, async-ness, placeholder
// rewrite, and the body of each command. No DatabaseClient wrapper, no
// class, no client.ts — the generated queries.ts imports the raw driver
// type and the function takes it directly.

use std::collections::BTreeMap;
use std::path::Path;

use crate::error::Result;
use crate::generator::GeneratedFile;
use crate::generator::keywords::{escape_ts_ident, ts_prop_access};
use crate::generator::placeholders::{SqlToken, query_has_slice_params, tokenize_query_params};
use crate::generator::typescript::common::{
    TsTypeMap, generate_params_type, generate_row_type, json_stringify,
};
use crate::ir::{QueryCommand, QueryDef, SqlcxIR};
use crate::utils::{camel_case, pascal_case};

pub struct BodyCtx<'a> {
    pub sql_const: &'a str,
    pub row_type: &'a str,
    /// Positional args as an array literal: `[params.a, params.b]` (empty → `[]`).
    pub values_arg: &'a str,
    /// Positional args comma-separated (empty when no params): `params.a, params.b`.
    pub values_spread: &'a str,
    pub command: QueryCommand,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TsPlaceholderStyle {
    Dollar,
    QuestionMark,
}

pub trait TsDriverShape: TsTypeMap {
    fn imports(&self) -> String;
    fn connection_type(&self) -> &'static str;
    fn connection_param(&self) -> &'static str;
    fn is_async(&self) -> bool;
    fn placeholder_style(&self) -> TsPlaceholderStyle {
        TsPlaceholderStyle::Dollar
    }
    /// Default: no rewrite (pg/bun-sql keep $N). Drivers using `?` override.
    /// Returned indices are occurrence order of $N in the rewritten SQL; an
    /// empty Vec means natural param-declaration order.
    fn rewrite_placeholders(&self, sql: &str) -> (String, Vec<u32>) {
        (sql.to_string(), Vec::new())
    }
    fn render_body(&self, ctx: &BodyCtx<'_>) -> (String, String);
}

fn build_ts_slice_preamble(query: &QueryDef, style: TsPlaceholderStyle) -> String {
    let tokens = tokenize_query_params(query);
    let mut lines = vec![
        "  const values: unknown[] = [];".to_string(),
        "  const sqlParts: string[] = [];".to_string(),
    ];

    for token in tokens {
        match token {
            SqlToken::Literal(lit) => {
                lines.push(format!("  sqlParts.push({});", json_stringify(&lit)));
            }
            SqlToken::ScalarParam(idx) => {
                let access = query
                    .params
                    .iter()
                    .find(|p| p.index == idx)
                    .map(|p| ts_prop_access("params", &p.name))
                    .unwrap_or_else(|| "undefined".to_string());
                lines.push(format!("  values.push({access});"));
                match style {
                    TsPlaceholderStyle::Dollar => {
                        lines.push("  sqlParts.push(`$${values.length}`);".to_string());
                    }
                    TsPlaceholderStyle::QuestionMark => {
                        lines.push("  sqlParts.push(\"?\");".to_string());
                    }
                }
            }
            SqlToken::SliceParam { index, .. } => {
                let access = query
                    .params
                    .iter()
                    .find(|p| p.index == index)
                    .map(|p| ts_prop_access("params", &p.name))
                    .unwrap_or_else(|| "[]".to_string());
                match style {
                    TsPlaceholderStyle::Dollar => {
                        lines.push(format!(
                            "  sqlParts.push({access}.map((v) => {{ values.push(v); return `$${{values.length}}`; }}).join(\", \"));"
                        ));
                    }
                    TsPlaceholderStyle::QuestionMark => {
                        lines.push(format!(
                            "  sqlParts.push({access}.map((v) => {{ values.push(v); return \"?\"; }}).join(\", \"));"
                        ));
                    }
                }
            }
        }
    }

    lines.push("  const querySql = sqlParts.join(\"\");".to_string());
    lines.join("\n")
}

pub fn generate_query_function<D: TsDriverShape + ?Sized>(driver: &D, query: &QueryDef) -> String {
    let raw_fn_name = camel_case(&query.name);
    let fn_name = escape_ts_ident(&raw_fn_name);
    let row_type_name = format!("{}Row", pascal_case(&query.name));
    let params_type_name = format!("{}Params", pascal_case(&query.name));
    let sql_const_name = format!("{raw_fn_name}Sql");
    let has_params = !query.params.is_empty();
    let has_slices = query_has_slice_params(&query.params);
    let row_type = generate_row_type(driver, query);
    let params_interface = generate_params_type(driver, query);
    let params_sig = if query.command == QueryCommand::BatchExec {
        if has_params {
            format!(", batch: readonly {params_type_name}[]")
        } else {
            ", batch: readonly Record<string, never>[]".to_string()
        }
    } else if has_params {
        format!(", params: {params_type_name}")
    } else {
        String::new()
    };

    let (sql_const_opt, return_type, body) = if has_slices {
        let preamble = build_ts_slice_preamble(query, driver.placeholder_style());
        let ctx = BodyCtx {
            sql_const: "querySql",
            row_type: &row_type_name,
            values_arg: "values",
            values_spread: "...values",
            command: query.command,
        };
        let (rt, exec_body) = driver.render_body(&ctx);
        (None, rt, format!("{preamble}\n{exec_body}"))
    } else {
        let (rewritten_sql, mut indices) = driver.rewrite_placeholders(&query.sql);
        if !query.param_occurrences.is_empty() && query.param_occurrences.len() == indices.len() {
            indices = query.param_occurrences.clone();
        }
        let sql_const = format!(
            "export const {sql_const_name} = {};",
            json_stringify(&rewritten_sql)
        );
        let values_spread = build_values_spread(query, &indices);
        let values_arg = if values_spread.is_empty() {
            "[]".to_string()
        } else {
            format!("[{values_spread}]")
        };
        let ctx = BodyCtx {
            sql_const: &sql_const_name,
            row_type: &row_type_name,
            values_arg: &values_arg,
            values_spread: &values_spread,
            command: query.command,
        };
        let (rt, body) = driver.render_body(&ctx);
        (Some(sql_const), rt, body)
    };
    let async_kw = if driver.is_async() { "async " } else { "" };
    let conn = format!(
        "{}: {}",
        driver.connection_param(),
        driver.connection_type()
    );
    let signature = format!(
        "export {async_kw}function {fn_name}({conn}{params_sig}): {return_type} {{\n{body}\n}}"
    );
    let mut parts: Vec<String> = Vec::new();
    if !row_type.is_empty() {
        parts.push(row_type);
    }
    if !params_interface.is_empty() {
        parts.push(params_interface);
    }
    if let Some(sql_const) = sql_const_opt {
        parts.push(sql_const);
    }
    parts.push(signature);
    parts.join("\n\n")
}

fn build_values_spread(query: &QueryDef, indices: &[u32]) -> String {
    if query.params.is_empty() {
        return String::new();
    }
    let args: Vec<String> = if indices.is_empty() {
        query
            .params
            .iter()
            .map(|p| ts_prop_access("params", &p.name))
            .collect()
    } else {
        indices
            .iter()
            .map(|idx| {
                query
                    .params
                    .iter()
                    .find(|p| p.index == *idx)
                    .map(|p| ts_prop_access("params", &p.name))
                    .unwrap_or_else(|| "undefined".to_string())
            })
            .collect()
    };
    args.join(", ")
}

pub fn generate_queries_file<D: TsDriverShape + ?Sized>(
    driver: &D,
    queries: &[QueryDef],
) -> String {
    let header = format!(
        "// Code generated by sqlcx. DO NOT EDIT.\n\n{}",
        driver.imports()
    );
    let functions: Vec<String> = queries
        .iter()
        .map(|q| generate_query_function(driver, q))
        .collect();
    if functions.is_empty() {
        format!("{header}\n")
    } else {
        format!("{header}\n\n{}", functions.join("\n\n"))
    }
}

pub fn generate_driver_files<D: TsDriverShape + ?Sized>(
    driver: &D,
    ir: &SqlcxIR,
) -> Result<Vec<GeneratedFile>> {
    let mut files = Vec::new();
    let mut grouped: BTreeMap<String, Vec<&QueryDef>> = BTreeMap::new();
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
            path: format!("{}.queries.ts", basename),
            content: generate_queries_file(driver, &owned),
        });
    }
    Ok(files)
}
