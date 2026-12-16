// Shared Python query-function generator. Per-driver divergence flows
// through `PyDriverShape`: imports, connection type, async-ness, placeholder
// rewrite, params-arg formatting, and the body of each command. No client.py,
// no wrappers — queries.py imports directly from the driver package.

use std::collections::BTreeMap;
use std::path::Path;

use crate::error::Result;
use crate::generator::GeneratedFile;
use crate::generator::keywords::escape_python_ident;
use crate::generator::placeholders::{SqlToken, query_has_slice_params, tokenize_sql_params};
use crate::generator::python::common::{
    PyTypeMap, escape_sql, generate_params_class, generate_row_class,
};
use crate::ir::{ColumnDef, ParamDef, QueryCommand, QueryDef, SqlcxIR};
use crate::utils::{pascal_case, snake_case};

pub struct PyBodyCtx<'a> {
    pub sql_const: &'a str,
    pub row_type: &'a str,
    pub params_arg: &'a str,
    pub command: QueryCommand,
    pub params: &'a [ParamDef],
    pub returns: &'a [ColumnDef],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PySliceStyle {
    PercentS,
    Dollar,
    QuestionMark,
}

pub trait PyDriverShape: PyTypeMap {
    /// Driver-specific import line appended to the common module header.
    fn driver_import(&self) -> &'static str;
    fn connection_type(&self) -> &'static str;
    fn is_async(&self) -> bool;
    fn slice_style(&self) -> PySliceStyle;
    fn slice_params_arg(&self) -> &'static str {
        "tuple(values)"
    }
    fn rewrite_sql(&self, query: &QueryDef) -> String;
    fn build_params_arg(&self, query: &QueryDef) -> String;
    fn render_body(&self, ctx: &PyBodyCtx<'_>) -> (String, String);
}

fn build_py_slice_preamble(query: &QueryDef, style: PySliceStyle) -> String {
    let tokens = tokenize_sql_params(&query.sql, &query.params);
    let mut lines = vec![
        "    values: list[Any] = []".to_string(),
        "    sql_parts: list[str] = []".to_string(),
    ];

    for tok in tokens {
        match tok {
            SqlToken::Literal(lit) => {
                let escaped_pct = if style == PySliceStyle::PercentS {
                    lit.replace('%', "%%")
                } else {
                    lit
                };
                lines.push(format!(
                    "    sql_parts.append(\"{}\")",
                    escape_sql(&escaped_pct)
                ));
            }
            SqlToken::ScalarParam(idx) => {
                let field = query
                    .params
                    .iter()
                    .find(|p| p.index == idx)
                    .map(|p| format!("params.{}", escape_python_ident(&p.name)))
                    .unwrap_or_else(|| "None".to_string());
                lines.push(format!("    values.append({field})"));
                match style {
                    PySliceStyle::PercentS => {
                        lines.push("    sql_parts.append(\"%s\")".to_string());
                    }
                    PySliceStyle::Dollar => {
                        lines.push("    sql_parts.append(f\"${len(values)}\")".to_string());
                    }
                    PySliceStyle::QuestionMark => {
                        lines.push("    sql_parts.append(\"?\")".to_string());
                    }
                }
            }
            SqlToken::SliceParam { index, .. } => {
                let field = query
                    .params
                    .iter()
                    .find(|p| p.index == index)
                    .map(|p| format!("params.{}", escape_python_ident(&p.name)))
                    .unwrap_or_else(|| "[]".to_string());
                match style {
                    PySliceStyle::PercentS => {
                        lines.push(format!(
                            "    sql_parts.append(\", \".join(\"%s\" for _ in {field}))"
                        ));
                        lines.push(format!("    values.extend({field})"));
                    }
                    PySliceStyle::Dollar => {
                        lines.push(format!(
                            "    sql_parts.append(\", \".join(f\"${{len(values) + i + 1}}\" for i in range(len({field}))))"
                        ));
                        lines.push(format!("    values.extend({field})"));
                    }
                    PySliceStyle::QuestionMark => {
                        lines.push(format!(
                            "    sql_parts.append(\", \".join(\"?\" for _ in {field}))"
                        ));
                        lines.push(format!("    values.extend({field})"));
                    }
                }
            }
        }
    }

    lines.push("    sql = \"\".join(sql_parts)".to_string());
    lines.join("\n")
}

pub fn generate_query_function<D: PyDriverShape + ?Sized>(driver: &D, query: &QueryDef) -> String {
    let raw_fn_name = snake_case(&query.name);
    let fn_name = escape_python_ident(&raw_fn_name);
    let row_class = generate_row_class(driver, query);
    let params_class = generate_params_class(driver, query);
    let has_params = !query.params.is_empty();
    let has_slices = query_has_slice_params(&query.params);
    let params_type_name = format!("{}Params", pascal_case(&query.name));
    let sql_const_name = format!("{}_SQL", raw_fn_name.to_uppercase());
    let params_sig = if query.command == QueryCommand::BatchExec {
        if has_params {
            format!(", batch: list[{params_type_name}]")
        } else {
            ", batch: list[None]".to_string()
        }
    } else if has_params {
        format!(", params: {params_type_name}")
    } else {
        String::new()
    };
    let row_type_name = format!("{}Row", pascal_case(&query.name));
    let (sql_const_opt, return_type, body) = if has_slices {
        let preamble = build_py_slice_preamble(query, driver.slice_style());
        let ctx = PyBodyCtx {
            sql_const: "sql",
            row_type: &row_type_name,
            params_arg: driver.slice_params_arg(),
            command: query.command,
            params: &query.params,
            returns: &query.returns,
        };
        let (rt, exec_body) = driver.render_body(&ctx);
        (None, rt, format!("{preamble}\n{exec_body}"))
    } else {
        let rewritten_sql = driver.rewrite_sql(query);
        let sql_const = format!("{sql_const_name} = \"{}\"", escape_sql(&rewritten_sql));
        let params_arg = driver.build_params_arg(query);
        let ctx = PyBodyCtx {
            sql_const: &sql_const_name,
            row_type: &row_type_name,
            params_arg: &params_arg,
            command: query.command,
            params: &query.params,
            returns: &query.returns,
        };
        let (rt, body) = driver.render_body(&ctx);
        (Some(sql_const), rt, body)
    };
    let def_kw = if driver.is_async() {
        "async def"
    } else {
        "def"
    };
    let signature = format!(
        "{def_kw} {fn_name}(conn: {}{params_sig}) -> {return_type}:\n{body}",
        driver.connection_type()
    );
    let mut parts: Vec<String> = Vec::new();
    if !row_class.is_empty() {
        parts.push(row_class);
    }
    if !params_class.is_empty() {
        parts.push(params_class);
    }
    if let Some(sql_const) = sql_const_opt {
        parts.push(sql_const);
    }
    parts.push(signature);
    parts.join("\n\n")
}

pub fn generate_queries_file<D: PyDriverShape + ?Sized>(
    driver: &D,
    queries: &[QueryDef],
) -> String {
    let header = format!(
        "# Code generated by sqlcx. DO NOT EDIT.\nfrom __future__ import annotations\n\nfrom dataclasses import dataclass\nfrom typing import Any\nfrom datetime import datetime\n{}",
        driver.driver_import()
    );
    let functions: Vec<String> = queries
        .iter()
        .map(|q| generate_query_function(driver, q))
        .collect();
    if functions.is_empty() {
        format!("{header}\n")
    } else {
        format!("{header}\n\n\n{}", functions.join("\n\n\n"))
    }
}

pub fn generate_driver_files<D: PyDriverShape + ?Sized>(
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
            path: format!("{}_queries.py", basename),
            content: generate_queries_file(driver, &owned),
        });
    }
    Ok(files)
}
