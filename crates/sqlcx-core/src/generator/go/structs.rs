use crate::error::Result;
use crate::generator::enums::{dedup_values, resolve_all_enum_names, sanitize_pascal_variants};
use crate::generator::keywords::escape_go_exported_ident;
use crate::generator::{GeneratedFile, SchemaGenerator, find_type_override};
use crate::ir::{ColumnDef, Overrides, SqlType, SqlTypeCategory, SqlcxIR};
use crate::utils::{escape_string, pascal_case};
use std::collections::{BTreeSet, HashMap};

const GO_ENUM_RESERVED: &[&str] = &[
    "String", "Error", "Bool", "Int", "Int64", "Float64", "Byte", "Rune", "Any", "Queries", "DBTX",
];

pub struct GoStructGenerator;

// ── Type mapping ──────────────────────────────────────────────────────────────

/// Map a SQL type to a Go type string (non-nullable), applying custom overrides first.
fn go_type(sql_type: &SqlType, overrides: &Overrides) -> String {
    if let Some(override_type) = find_type_override(sql_type, overrides) {
        return match override_type {
            "string" | "str" => "string".to_string(),
            "number" | "int" => "int64".to_string(),
            "float" => "float64".to_string(),
            "boolean" | "bool" => "bool".to_string(),
            other => other.to_string(),
        };
    }
    if let Some(elem) = &sql_type.element_type {
        return format!("[]{}", go_type(elem, overrides));
    }
    match sql_type.category {
        SqlTypeCategory::String | SqlTypeCategory::Uuid | SqlTypeCategory::Enum => {
            "string".to_string()
        }
        SqlTypeCategory::Number => {
            let raw_upper = sql_type.raw.to_uppercase();
            if raw_upper.contains("REAL")
                || raw_upper.contains("FLOAT")
                || raw_upper.contains("DOUBLE")
                || raw_upper.contains("DECIMAL")
                || raw_upper.contains("NUMERIC")
            {
                "float64".to_string()
            } else {
                "int64".to_string()
            }
        }
        SqlTypeCategory::Boolean => "bool".to_string(),
        SqlTypeCategory::Date => "time.Time".to_string(),
        SqlTypeCategory::Json => "json.RawMessage".to_string(),
        SqlTypeCategory::Binary => "[]byte".to_string(),
        SqlTypeCategory::Unknown => "interface{}".to_string(),
    }
}

/// Map a SQL type to a Go type string (non-nullable), resolving standalone and inline enums.
fn go_model_type(
    table_name: &str,
    col_name: &str,
    sql_type: &SqlType,
    overrides: &Overrides,
    standalone_enums: &HashMap<String, String>,
    inline_enums: &HashMap<(String, String), String>,
) -> String {
    if find_type_override(sql_type, overrides).is_some() {
        return go_type(sql_type, overrides);
    }
    if let Some(elem) = &sql_type.element_type {
        return format!(
            "[]{}",
            go_model_type(
                table_name,
                col_name,
                elem,
                overrides,
                standalone_enums,
                inline_enums,
            )
        );
    }
    if sql_type.category == SqlTypeCategory::Enum {
        if let Some(enum_name) = &sql_type.enum_name
            && let Some(resolved) = standalone_enums.get(&enum_name.to_lowercase())
        {
            return resolved.clone();
        }
        if let Some(resolved) = inline_enums.get(&(table_name.to_string(), col_name.to_string())) {
            return resolved.clone();
        }
    }
    go_type(sql_type, overrides)
}

fn nullable_go_model_type(
    table_name: &str,
    col_name: &str,
    sql_type: &SqlType,
    overrides: &Overrides,
    standalone_enums: &HashMap<String, String>,
    inline_enums: &HashMap<(String, String), String>,
) -> String {
    let base = go_model_type(
        table_name,
        col_name,
        sql_type,
        overrides,
        standalone_enums,
        inline_enums,
    );
    if base.starts_with('*') {
        base
    } else {
        format!("*{}", base)
    }
}

/// Wrap a Go type for nullable columns (pointer type).
fn nullable_go_type(sql_type: &SqlType, overrides: &Overrides) -> String {
    let base = go_type(sql_type, overrides);
    if base.starts_with('*') {
        base
    } else {
        format!("*{}", base)
    }
}

/// Collect Go imports needed for a set of columns after applying overrides.
fn collect_imports(columns: &[ColumnDef], overrides: &Overrides) -> BTreeSet<String> {
    let mut imports = BTreeSet::new();
    for col in columns {
        collect_type_imports(&col.sql_type, overrides, &mut imports);
    }
    imports
}

fn collect_type_imports(sql_type: &SqlType, overrides: &Overrides, imports: &mut BTreeSet<String>) {
    let resolved = go_type(sql_type, overrides);
    if resolved.contains("time.") {
        imports.insert("time".to_string());
    }
    if resolved.contains("json.") {
        imports.insert("encoding/json".to_string());
    }
}

fn format_imports(imports: &BTreeSet<String>) -> String {
    if imports.is_empty() {
        return String::new();
    }
    let lines: Vec<String> = imports.iter().map(|i| format!("\t\"{}\"", i)).collect();
    format!("import (\n{}\n)\n", lines.join("\n"))
}

// ── Enum & struct generation ──────────────────────────────────────────────────

fn generate_go_enum(type_name: &str, raw_values: &[String]) -> String {
    let values = dedup_values(raw_values);
    if values.is_empty() {
        return format!(
            "type {type_name} string\n\nfunc (e {type_name}) Valid() bool {{\n\treturn false\n}}"
        );
    }

    let variants = sanitize_pascal_variants(&values, &[]);
    let const_names: Vec<String> = variants.iter().map(|v| format!("{type_name}{v}")).collect();
    let max_len = const_names.iter().map(|s| s.len()).max().unwrap_or(0);

    let const_lines: Vec<String> = const_names
        .iter()
        .zip(values.iter())
        .map(|(cname, raw)| {
            let pad = " ".repeat(max_len.saturating_sub(cname.len()) + 1);
            format!("\t{cname}{pad}{type_name} = \"{}\"", escape_string(raw))
        })
        .collect();

    format!(
        "type {type_name} string\n\nconst (\n{}\n)\n\nfunc (e {type_name}) Valid() bool {{\n\tswitch e {{\n\tcase {}:\n\t\treturn true\n\tdefault:\n\t\treturn false\n\t}}\n}}",
        const_lines.join("\n"),
        const_names.join(", ")
    )
}

fn generate_select_struct(
    table_name: &str,
    columns: &[ColumnDef],
    overrides: &Overrides,
    standalone_enums: &HashMap<String, String>,
    inline_enums: &HashMap<(String, String), String>,
) -> String {
    let struct_name = escape_go_exported_ident(&pascal_case(table_name));
    let resolved_types: Vec<String> = columns
        .iter()
        .map(|col| {
            if col.nullable {
                nullable_go_model_type(
                    table_name,
                    &col.name,
                    &col.sql_type,
                    overrides,
                    standalone_enums,
                    inline_enums,
                )
            } else {
                go_model_type(
                    table_name,
                    &col.name,
                    &col.sql_type,
                    overrides,
                    standalone_enums,
                    inline_enums,
                )
            }
        })
        .collect();
    let max_type_len = resolved_types.iter().map(|s| s.len()).max().unwrap_or(0);

    let fields: Vec<String> = columns
        .iter()
        .zip(resolved_types.iter())
        .map(|(col, field_type)| {
            let field_name = escape_go_exported_ident(&pascal_case(&col.name));
            let pad = compute_padding(&field_name, columns, false);
            let type_pad = " ".repeat(max_type_len.saturating_sub(field_type.len()) + 1);
            format!(
                "\t{}{}{}{}`db:\"{}\" json:\"{}\"`",
                field_name, pad, field_type, type_pad, col.name, col.name,
            )
        })
        .collect();
    format!("type {} struct {{\n{}\n}}", struct_name, fields.join("\n"))
}

fn generate_insert_struct(
    table_name: &str,
    columns: &[ColumnDef],
    overrides: &Overrides,
    standalone_enums: &HashMap<String, String>,
    inline_enums: &HashMap<(String, String), String>,
) -> String {
    // Filter to only insertable columns: skip PK with default and auto-timestamps
    let insertable: Vec<&ColumnDef> = columns
        .iter()
        .filter(|col| !(col.has_default && col.name == "id"))
        .filter(|col| !(col.has_default && col.name == "created_at"))
        .collect();

    let resolved_types: Vec<String> = insertable
        .iter()
        .map(|col| {
            if col.nullable || col.has_default {
                nullable_go_model_type(
                    table_name,
                    &col.name,
                    &col.sql_type,
                    overrides,
                    standalone_enums,
                    inline_enums,
                )
            } else {
                go_model_type(
                    table_name,
                    &col.name,
                    &col.sql_type,
                    overrides,
                    standalone_enums,
                    inline_enums,
                )
            }
        })
        .collect();
    let max_type_len = resolved_types.iter().map(|s| s.len()).max().unwrap_or(0);

    let struct_name = format!("Insert{}", pascal_case(table_name));
    let fields: Vec<String> = insertable
        .iter()
        .zip(resolved_types.iter())
        .map(|(col, field_type)| {
            let field_name = escape_go_exported_ident(&pascal_case(&col.name));
            let pad = compute_padding_refs(&field_name, &insertable);
            let type_pad = " ".repeat(max_type_len.saturating_sub(field_type.len()) + 1);
            format!(
                "\t{}{}{}{}`db:\"{}\" json:\"{}\"`",
                field_name, pad, field_type, type_pad, col.name, col.name,
            )
        })
        .collect();
    format!(
        "// {} has optional fields for columns with defaults\ntype {} struct {{\n{}\n}}",
        struct_name,
        struct_name,
        fields.join("\n")
    )
}

/// Compute field name padding for alignment.
fn compute_padding(field_name: &str, columns: &[ColumnDef], _nullable_insert: bool) -> String {
    let max_len = columns
        .iter()
        .map(|c| escape_go_exported_ident(&pascal_case(&c.name)).len())
        .max()
        .unwrap_or(0);
    let pad = max_len.saturating_sub(field_name.len()) + 1;
    " ".repeat(pad)
}

fn compute_padding_refs(field_name: &str, columns: &[&ColumnDef]) -> String {
    let max_len = columns
        .iter()
        .map(|c| escape_go_exported_ident(&pascal_case(&c.name)).len())
        .max()
        .unwrap_or(0);
    let pad = max_len.saturating_sub(field_name.len()) + 1;
    " ".repeat(pad)
}

// ── Generator ─────────────────────────────────────────────────────────────────

impl GoStructGenerator {
    pub fn generate_models_file(&self, ir: &SqlcxIR, overrides: &Overrides) -> String {
        let mut parts: Vec<String> = Vec::new();
        let table_names = ir.tables.iter().flat_map(|t| {
            let sel = escape_go_exported_ident(&pascal_case(&t.name));
            let ins = format!("Insert{}", pascal_case(&t.name));
            [sel, ins]
        });
        let resolved_enums = resolve_all_enum_names(ir, overrides, GO_ENUM_RESERVED, table_names);
        let standalone_enums = resolved_enums.standalone;
        let inline_enums = resolved_enums.inline_map;
        let inline_specs = resolved_enums.inline_specs;

        parts.push("// Code generated by sqlcx. DO NOT EDIT.".to_string());
        parts.push("package db".to_string());

        // Collect all imports
        let mut all_imports = BTreeSet::new();
        for table in &ir.tables {
            let sel_imports = collect_imports(&table.columns, overrides);
            all_imports.extend(sel_imports);
        }
        let imports_str = format_imports(&all_imports);
        if !imports_str.is_empty() {
            parts.push(imports_str);
        }

        // Standalone CREATE TYPE ... AS ENUM definitions
        for enum_def in &ir.enums {
            let key = enum_def.name.to_lowercase();
            if let Some(type_name) = standalone_enums.get(&key) {
                parts.push(generate_go_enum(type_name, &enum_def.values));
            }
        }

        // Inline column @enum(...) and MySQL ENUM(...) definitions
        for spec in &inline_specs {
            parts.push(generate_go_enum(&spec.type_name, &spec.values));
        }

        for table in &ir.tables {
            parts.push(generate_select_struct(
                &table.name,
                &table.columns,
                overrides,
                &standalone_enums,
                &inline_enums,
            ));
            parts.push(generate_insert_struct(
                &table.name,
                &table.columns,
                overrides,
                &standalone_enums,
                &inline_enums,
            ));
        }

        parts.join("\n\n") + "\n"
    }
}

impl SchemaGenerator for GoStructGenerator {
    fn generate(&self, ir: &SqlcxIR, overrides: &Overrides) -> Result<GeneratedFile> {
        Ok(GeneratedFile {
            path: "models.go".to_string(),
            content: self.generate_models_file(ir, overrides),
        })
    }
}

// ── Public helpers for driver generator ───────────────────────────────────────

/// Get the Go type for a column (used by the driver generator for scan types).
pub fn go_column_type(col: &ColumnDef) -> String {
    go_column_type_with_overrides(col, &Overrides::new())
}

/// Get the Go type for a column, applying custom type overrides.
pub fn go_column_type_with_overrides(col: &ColumnDef, overrides: &Overrides) -> String {
    if col.nullable {
        nullable_go_type(&col.sql_type, overrides)
    } else {
        go_type(&col.sql_type, overrides)
    }
}

/// Get the base Go type for a SqlType (non-nullable).
pub fn go_base_type(sql_type: &SqlType) -> String {
    go_base_type_with_overrides(sql_type, &Overrides::new())
}

/// Get the base Go type for a SqlType (non-nullable), applying custom type overrides.
pub fn go_base_type_with_overrides(sql_type: &SqlType, overrides: &Overrides) -> String {
    go_type(sql_type, overrides)
}

/// Collect imports needed for a set of columns.
pub fn go_imports_for_columns(columns: &[ColumnDef]) -> BTreeSet<String> {
    go_imports_for_columns_with_overrides(columns, &Overrides::new())
}

/// Collect imports needed for a set of columns after applying custom type overrides.
pub fn go_imports_for_columns_with_overrides(
    columns: &[ColumnDef],
    overrides: &Overrides,
) -> BTreeSet<String> {
    collect_imports(columns, overrides)
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::DatabaseParser;
    use crate::parser::postgres::PostgresParser;
    use std::collections::HashMap;

    fn parse_fixture_ir() -> SqlcxIR {
        let schema_sql = include_str!("../../../../../tests/fixtures/schema.sql");
        let parser = PostgresParser::new();
        let (tables, enums) = parser.parse_schema(schema_sql).unwrap();
        SqlcxIR {
            tables,
            queries: vec![],
            enums,
        }
    }

    #[test]
    fn generates_models_file() {
        let ir = parse_fixture_ir();
        let gen_ = GoStructGenerator;
        let content = gen_.generate_models_file(&ir, &HashMap::new());
        assert!(content.contains("package db"));
        assert!(content.contains("type Users struct {"));
        assert!(content.contains("type InsertUsers struct {"));
        assert!(content.contains("type Posts struct {"));
        assert!(content.contains("type InsertPosts struct {"));
        insta::assert_snapshot!("go_structs_models", content);
    }

    #[test]
    fn applies_custom_type_overrides_and_prunes_unused_imports() {
        let schema = r#"
CREATE TABLE invoices (
  id UUID PRIMARY KEY,
  amount NUMERIC(10, 2) NOT NULL,
  issued_at TIMESTAMP NOT NULL,
  payload JSONB,
  tags UUID[] NOT NULL
);
"#;
        let parser = PostgresParser::new();
        let (tables, enums) = parser.parse_schema(schema).unwrap();
        let ir = SqlcxIR {
            tables,
            queries: vec![],
            enums,
        };
        let mut overrides = HashMap::new();
        overrides.insert("uuid".to_string(), "uuid.UUID".to_string());
        overrides.insert("numeric".to_string(), "decimal.Decimal".to_string());
        overrides.insert("timestamp".to_string(), "string".to_string());
        overrides.insert("jsonb".to_string(), "string".to_string());

        let content = GoStructGenerator.generate_models_file(&ir, &overrides);
        assert!(content.contains("Id       uuid.UUID"));
        assert!(content.contains("Amount   decimal.Decimal"));
        assert!(content.contains("IssuedAt string"));
        assert!(content.contains("Payload  *string"));
        assert!(content.contains("Tags     []uuid.UUID"));
        assert!(!content.contains("\"time\""));
        assert!(!content.contains("\"encoding/json\""));
    }
}
