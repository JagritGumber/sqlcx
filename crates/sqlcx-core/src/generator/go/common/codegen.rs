// Shared codegen helpers for Go drivers.
//
// Row struct, result struct, scan-field list, function signature, and SQL
// escape are identical across database/sql and pgx. Client interfaces and
// query-function bodies stay per-driver.

use crate::generator::go::structs::{go_base_type_with_overrides, go_column_type_with_overrides};
use crate::generator::keywords::{escape_go_exported_ident, escape_go_param_ident};
use crate::generator::placeholders::{SqlToken, tokenize_sql_params};
use crate::ir::{ColumnDef, Overrides, QueryDef};
use crate::utils::pascal_case;

/// Generate the row struct for queries that return non-table columns.
pub fn generate_row_struct(query: &QueryDef) -> Option<String> {
    generate_row_struct_with_overrides(query, &Overrides::new())
}

/// Generate the row struct applying custom type overrides.
pub fn generate_row_struct_with_overrides(
    query: &QueryDef,
    overrides: &Overrides,
) -> Option<String> {
    if query.returns.is_empty() {
        return None;
    }
    let type_name = format!("{}Row", pascal_case(&query.name));
    let fields: Vec<String> = query
        .returns
        .iter()
        .map(|col| {
            let field_name =
                escape_go_exported_ident(&pascal_case(col.alias.as_deref().unwrap_or(&col.name)));
            let field_type = go_column_type_with_overrides(col, overrides);
            format!(
                "\t{} {} `db:\"{}\" json:\"{}\"`",
                field_name,
                field_type,
                col.alias.as_deref().unwrap_or(&col.name),
                col.alias.as_deref().unwrap_or(&col.name),
            )
        })
        .collect();
    Some(format!(
        "type {} struct {{\n{}\n}}",
        type_name,
        fields.join("\n")
    ))
}

/// Generate a result struct for :execresult queries.
pub fn generate_result_struct(query: &QueryDef) -> String {
    let type_name = format!("{}Result", pascal_case(&query.name));
    format!("type {} struct {{\n\tRowsAffected int64\n}}", type_name)
}

/// Generate a params struct for :batchexec queries.
pub fn generate_batch_params_struct(query: &QueryDef, overrides: &Overrides) -> Option<String> {
    if query.params.is_empty() {
        return None;
    }
    let type_name = format!("{}Params", pascal_case(&query.name));
    let fields: Vec<String> = query
        .params
        .iter()
        .map(|p| {
            let field_name = escape_go_exported_ident(&pascal_case(&p.name));
            let col = ColumnDef {
                name: p.name.clone(),
                alias: None,
                source_table: None,
                sql_type: p.sql_type.clone(),
                nullable: false,
                has_default: false,
            };
            let field_type = param_go_type(&col, overrides);
            format!(
                "\t{} {} `db:\"{}\" json:\"{}\"`",
                field_name, field_type, p.name, p.name
            )
        })
        .collect();
    Some(format!(
        "type {} struct {{\n{}\n}}",
        type_name,
        fields.join("\n")
    ))
}

/// Generate batch item field args (`item.Name, item.Email`) for :batchexec queries.
pub fn batch_item_args(query: &QueryDef, occurrence_indices: &[u32]) -> String {
    if query.params.is_empty() {
        return String::new();
    }
    let args: Vec<String> = if occurrence_indices.is_empty() {
        query
            .params
            .iter()
            .map(|p| format!("item.{}", escape_go_exported_ident(&pascal_case(&p.name))))
            .collect()
    } else {
        occurrence_indices
            .iter()
            .map(|idx| {
                query
                    .params
                    .iter()
                    .find(|p| p.index == *idx)
                    .map(|p| format!("item.{}", escape_go_exported_ident(&pascal_case(&p.name))))
                    .unwrap_or_else(|| "nil".to_string())
            })
            .collect()
    };
    format!(", {}", args.join(", "))
}

/// Generate scan fields (&i.FieldName) for a row.
pub fn scan_fields(columns: &[ColumnDef]) -> String {
    columns
        .iter()
        .map(|col| {
            let field_name =
                escape_go_exported_ident(&pascal_case(col.alias.as_deref().unwrap_or(&col.name)));
            format!("&i.{}", field_name)
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Generate the function signature params for a query.
pub fn func_params(query: &QueryDef) -> String {
    func_params_with_overrides(query, &Overrides::new())
}

/// Generate the function signature params for a query applying custom type overrides.
pub fn func_params_with_overrides(query: &QueryDef, overrides: &Overrides) -> String {
    if query.params.is_empty() {
        return "ctx context.Context".to_string();
    }
    let params: Vec<String> = query
        .params
        .iter()
        .map(|p| {
            let col = ColumnDef {
                name: p.name.clone(),
                alias: None,
                source_table: None,
                sql_type: p.sql_type.clone(),
                nullable: false,
                has_default: false,
            };
            format!(
                "{} {}",
                escape_go_param_ident(&p.name),
                param_go_type(&col, overrides)
            )
        })
        .collect();
    format!("ctx context.Context, {}", params.join(", "))
}

/// Generate the args list for ExecContext/QueryContext/Exec/Query calls.
pub fn query_args(query: &QueryDef) -> String {
    if query.params.is_empty() {
        return String::new();
    }
    let args: Vec<String> = query
        .params
        .iter()
        .map(|p| escape_go_param_ident(&p.name))
        .collect();
    format!(", {}", args.join(", "))
}

/// Escape a SQL string for embedding as a Go string literal.
pub fn escape_sql(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('\t', "\\t")
}

/// Build Go dynamic SQL + args preamble for queries containing `sqlc.slice(...)`.
/// Uses `queryBuf` (`strings.Builder`) and `queryArgs` (`[]any` / `[]interface{}`).
pub fn build_go_slice_preamble(query: &QueryDef, numbered_dollar: bool, any_type: &str) -> String {
    let tokens = tokenize_sql_params(&query.sql, &query.params);
    let mut lines = vec![
        "\tvar queryBuf strings.Builder".to_string(),
        format!("\tqueryArgs := make([]{any_type}, 0)"),
    ];

    for tok in tokens {
        match tok {
            SqlToken::Literal(lit) => {
                lines.push(format!("\tqueryBuf.WriteString(\"{}\")", escape_sql(&lit)));
            }
            SqlToken::ScalarParam(idx) => {
                let pname = query
                    .params
                    .iter()
                    .find(|p| p.index == idx)
                    .map(|p| escape_go_param_ident(&p.name))
                    .unwrap_or_else(|| "nil".to_string());
                lines.push(format!("\tqueryArgs = append(queryArgs, {pname})"));
                if numbered_dollar {
                    lines.push(
                        "\tqueryBuf.WriteString(fmt.Sprintf(\"$%d\", len(queryArgs)))".to_string(),
                    );
                } else {
                    lines.push("\tqueryBuf.WriteString(\"?\")".to_string());
                }
            }
            SqlToken::SliceParam { index, .. } => {
                let pname = query
                    .params
                    .iter()
                    .find(|p| p.index == index)
                    .map(|p| escape_go_param_ident(&p.name))
                    .unwrap_or_else(|| "nil".to_string());
                lines.push(format!("\tfor idx, v := range {pname} {{"));
                lines.push("\t\tif idx > 0 {".to_string());
                lines.push("\t\t\tqueryBuf.WriteString(\", \")".to_string());
                lines.push("\t\t}".to_string());
                lines.push("\t\tqueryArgs = append(queryArgs, v)".to_string());
                if numbered_dollar {
                    lines.push(
                        "\t\tqueryBuf.WriteString(fmt.Sprintf(\"$%d\", len(queryArgs)))"
                            .to_string(),
                    );
                } else {
                    lines.push("\t\tqueryBuf.WriteString(\"?\")".to_string());
                }
                lines.push("\t}".to_string());
            }
        }
    }

    format!("{}\n", lines.join("\n"))
}

/// Generate a Go function parameter type from a column (pointer if nullable).
fn param_go_type(col: &ColumnDef, overrides: &Overrides) -> String {
    let base = go_base_type_with_overrides(&col.sql_type, overrides);
    if col.nullable && !base.starts_with('*') {
        format!("*{}", base)
    } else {
        base
    }
}
