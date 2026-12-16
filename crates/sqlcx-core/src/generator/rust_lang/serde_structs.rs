use std::collections::HashMap;

use crate::error::Result;
use crate::generator::enums::{dedup_values, resolve_all_enum_names, sanitize_pascal_variants};
use crate::generator::keywords::{
    escape_rust_ident, escape_rust_type_ident, rust_ident_needs_rename,
};
use crate::generator::rust_lang::common::rust_type_with_overrides;
use crate::generator::{GeneratedFile, SchemaGenerator, find_type_override};
use crate::ir::{ColumnDef, Overrides, SqlType, SqlTypeCategory, SqlcxIR};
use crate::utils::{escape_string, pascal_case};

const RUST_ENUM_RESERVED: &[&str] = &[
    "Self",
    "String",
    "Option",
    "Result",
    "Vec",
    "Box",
    "Copy",
    "Clone",
    "Debug",
    "Serialize",
    "Deserialize",
];

const RUST_VARIANT_RESERVED: &[&str] = &["Self", "None", "Some", "Ok", "Err", "Default"];

pub struct SerdeStructGenerator;

// ── Type mapping ──────────────────────────────────────────────────────────────

fn resolve_model_sql_type(
    table_name: &str,
    col_name: &str,
    sql_type: &SqlType,
    overrides: &Overrides,
    standalone_enums: &HashMap<String, String>,
    inline_enums: &HashMap<(String, String), String>,
) -> String {
    if find_type_override(sql_type, overrides).is_some() {
        return rust_type_with_overrides(sql_type, overrides);
    }

    if let Some(elem) = &sql_type.element_type {
        let inner = resolve_model_sql_type(
            table_name,
            col_name,
            elem,
            overrides,
            standalone_enums,
            inline_enums,
        );
        return format!("Vec<{inner}>");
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

    rust_type_with_overrides(sql_type, overrides)
}

/// Build a select-row field type: nullable columns get `Option<T>`.
#[cfg(test)]
fn select_field_type(col: &ColumnDef, overrides: &Overrides) -> String {
    select_field_type_with_enums("", col, overrides, &HashMap::new(), &HashMap::new())
}

fn select_field_type_with_enums(
    table_name: &str,
    col: &ColumnDef,
    overrides: &Overrides,
    standalone_enums: &HashMap<String, String>,
    inline_enums: &HashMap<(String, String), String>,
) -> String {
    let base = resolve_model_sql_type(
        table_name,
        &col.name,
        &col.sql_type,
        overrides,
        standalone_enums,
        inline_enums,
    );
    if col.nullable && !base.starts_with("Option<") {
        format!("Option<{}>", base)
    } else {
        base
    }
}

/// Build an insert-row field type: columns with defaults or nullable become `Option<T>`.
#[cfg(test)]
fn insert_field_type(col: &ColumnDef, overrides: &Overrides) -> String {
    insert_field_type_with_enums("", col, overrides, &HashMap::new(), &HashMap::new())
}

fn insert_field_type_with_enums(
    table_name: &str,
    col: &ColumnDef,
    overrides: &Overrides,
    standalone_enums: &HashMap<String, String>,
    inline_enums: &HashMap<(String, String), String>,
) -> String {
    let base = resolve_model_sql_type(
        table_name,
        &col.name,
        &col.sql_type,
        overrides,
        standalone_enums,
        inline_enums,
    );
    if (col.has_default || col.nullable) && !base.starts_with("Option<") {
        format!("Option<{}>", base)
    } else {
        base
    }
}

// ── Import collection ─────────────────────────────────────────────────────────

/// Collect the set of imports needed based on resolved column types after overrides.
fn collect_imports(tables: &[crate::ir::TableDef], overrides: &Overrides) -> Vec<String> {
    let mut needs_chrono = false;
    let mut needs_serde_json = false;

    for table in tables {
        for col in &table.columns {
            check_type_imports(
                &col.sql_type,
                overrides,
                &mut needs_chrono,
                &mut needs_serde_json,
            );
        }
    }

    let mut imports = vec!["use serde::{Deserialize, Serialize};".to_string()];
    if needs_chrono {
        imports.push("use chrono;".to_string());
    }
    if needs_serde_json {
        imports.push("use serde_json;".to_string());
    }
    imports
}

fn check_type_imports(
    sql_type: &SqlType,
    overrides: &Overrides,
    needs_chrono: &mut bool,
    needs_serde_json: &mut bool,
) {
    let resolved = rust_type_with_overrides(sql_type, overrides);
    if resolved.contains("chrono::") {
        *needs_chrono = true;
    }
    if resolved.contains("serde_json::") {
        *needs_serde_json = true;
    }
}

// ── Enum & struct generation ──────────────────────────────────────────────────

fn generate_rust_enum(
    type_name: &str,
    sql_type_name: Option<&str>,
    raw_values: &[String],
) -> String {
    let values = dedup_values(raw_values);
    if values.is_empty() {
        return format!(
            "#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]\npub enum {type_name} {{}}"
        );
    }

    let variants = sanitize_pascal_variants(&values, RUST_VARIANT_RESERVED);
    let mut variant_lines = Vec::with_capacity(values.len());
    let mut match_arms = Vec::with_capacity(values.len());
    for (raw, ident) in values.iter().zip(variants.iter()) {
        let escaped = escape_string(raw);
        variant_lines.push(format!(
            "    #[serde(rename = \"{escaped}\")]\n    #[sqlx(rename = \"{escaped}\")]\n    {ident},"
        ));
        match_arms.push(format!("            Self::{ident} => \"{escaped}\","));
    }

    let type_name_attr = match sql_type_name {
        Some(pg_name) => format!("\n#[sqlx(type_name = \"{}\")]", escape_string(pg_name)),
        None => String::new(),
    };

    format!(
        "#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, sqlx::Type)]{type_name_attr}\npub enum {type_name} {{\n{}\n}}\n\nimpl {type_name} {{\n    pub fn as_str(&self) -> &'static str {{\n        match self {{\n{}\n        }}\n    }}\n}}\n\nimpl std::fmt::Display for {type_name} {{\n    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {{\n        f.write_str(self.as_str())\n    }}\n}}",
        variant_lines.join("\n"),
        match_arms.join("\n")
    )
}

fn generate_select_struct(
    table: &crate::ir::TableDef,
    overrides: &Overrides,
    standalone_enums: &HashMap<String, String>,
    inline_enums: &HashMap<(String, String), String>,
) -> String {
    let name = escape_rust_type_ident(&pascal_case(&table.name));
    let fields: Vec<String> = table
        .columns
        .iter()
        .map(|col| {
            let field_name = escape_rust_ident(&col.name);
            let field_type = select_field_type_with_enums(
                &table.name,
                col,
                overrides,
                standalone_enums,
                inline_enums,
            );
            if rust_ident_needs_rename(&col.name) {
                let raw = escape_string(&col.name);
                format!(
                    "    #[serde(rename = \"{raw}\")]\n    #[sqlx(rename = \"{raw}\")]\n    pub {field_name}: {field_type},"
                )
            } else {
                format!("    pub {field_name}: {field_type},")
            }
        })
        .collect();

    format!(
        "#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]\npub struct {} {{\n{}\n}}",
        name,
        fields.join("\n")
    )
}

fn generate_insert_struct(
    table: &crate::ir::TableDef,
    overrides: &Overrides,
    standalone_enums: &HashMap<String, String>,
    inline_enums: &HashMap<(String, String), String>,
) -> String {
    let name = format!("Insert{}", pascal_case(&table.name));
    let fields: Vec<String> = table
        .columns
        .iter()
        .map(|col| {
            let field_name = escape_rust_ident(&col.name);
            let field_type = insert_field_type_with_enums(
                &table.name,
                col,
                overrides,
                standalone_enums,
                inline_enums,
            );
            if rust_ident_needs_rename(&col.name) {
                let raw = escape_string(&col.name);
                format!("    #[serde(rename = \"{raw}\")]\n    pub {field_name}: {field_type},")
            } else {
                format!("    pub {field_name}: {field_type},")
            }
        })
        .collect();

    format!(
        "/// Insert type for {} - columns with defaults are optional\n#[derive(Debug, Clone, Serialize, Deserialize)]\npub struct {} {{\n{}\n}}",
        table.name,
        name,
        fields.join("\n")
    )
}

// ── Generator ─────────────────────────────────────────────────────────────────

impl SerdeStructGenerator {
    pub fn generate_schema_file(&self, ir: &SqlcxIR, overrides: &Overrides) -> String {
        let mut parts: Vec<String> = Vec::new();
        let table_names = ir.tables.iter().flat_map(|t| {
            let sel = escape_rust_type_ident(&pascal_case(&t.name));
            let ins = format!("Insert{}", pascal_case(&t.name));
            [sel, ins]
        });
        let resolved_enums = resolve_all_enum_names(ir, overrides, RUST_ENUM_RESERVED, table_names);
        let mut standalone_enums = resolved_enums.standalone;
        let inline_enums = resolved_enums.inline_map;
        let inline_specs = resolved_enums.inline_specs;

        // Standalone enums with zero values cannot derive sqlx::Type; keep their columns as String.
        let empty_standalone: Vec<String> = ir
            .enums
            .iter()
            .filter(|e| dedup_values(&e.values).is_empty())
            .map(|e| e.name.to_lowercase())
            .collect();
        for key in &empty_standalone {
            standalone_enums.remove(key);
        }

        parts.push("// Code generated by sqlcx. DO NOT EDIT.".to_string());

        // Imports
        let imports = collect_imports(&ir.tables, overrides);
        parts.push(imports.join("\n"));

        // Standalone CREATE TYPE ... AS ENUM definitions
        for enum_def in &ir.enums {
            let key = enum_def.name.to_lowercase();
            if let Some(type_name) = standalone_enums.get(&key) {
                parts.push(generate_rust_enum(
                    type_name,
                    Some(&enum_def.name),
                    &enum_def.values,
                ));
            }
        }

        // Inline column @enum(...) and MySQL ENUM(...) definitions
        for spec in &inline_specs {
            parts.push(generate_rust_enum(&spec.type_name, None, &spec.values));
        }

        // Structs for each table
        for table in &ir.tables {
            parts.push(generate_select_struct(
                table,
                overrides,
                &standalone_enums,
                &inline_enums,
            ));
            parts.push(generate_insert_struct(
                table,
                overrides,
                &standalone_enums,
                &inline_enums,
            ));
        }

        parts.join("\n\n") + "\n"
    }
}

impl SchemaGenerator for SerdeStructGenerator {
    fn generate(&self, ir: &SqlcxIR, overrides: &Overrides) -> Result<GeneratedFile> {
        Ok(GeneratedFile {
            path: "models.rs".to_string(),
            content: self.generate_schema_file(ir, overrides),
        })
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::generator::rust_lang::common::{date_type, number_type};
    use crate::ir::*;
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
    fn generates_schema_file() {
        let ir = parse_fixture_ir();
        let gen_ = SerdeStructGenerator;
        let content = gen_.generate_schema_file(&ir, &HashMap::new());
        assert!(content.contains("use serde::{Deserialize, Serialize};"));
        assert!(content.contains("pub struct Users {"));
        assert!(content.contains("pub struct InsertUsers {"));
        assert!(content.contains("pub struct Posts {"));
        assert!(content.contains("pub struct InsertPosts {"));
        assert!(content.contains("sqlx::FromRow"));
        insta::assert_snapshot!("serde_structs_schema", content);
    }

    #[test]
    fn select_field_nullable_wraps_option() {
        let col = ColumnDef {
            name: "bio".to_string(),
            alias: None,
            source_table: None,
            sql_type: SqlType {
                raw: "text".to_string(),
                normalized: "text".to_string(),
                category: SqlTypeCategory::String,
                element_type: None,
                enum_name: None,
                enum_values: None,
                json_shape: None,
            },
            nullable: true,
            has_default: false,
        };
        assert_eq!(select_field_type(&col, &HashMap::new()), "Option<String>");
    }

    #[test]
    fn insert_field_default_wraps_option() {
        let col = ColumnDef {
            name: "status".to_string(),
            alias: None,
            source_table: None,
            sql_type: SqlType {
                raw: "text".to_string(),
                normalized: "text".to_string(),
                category: SqlTypeCategory::String,
                element_type: None,
                enum_name: None,
                enum_values: None,
                json_shape: None,
            },
            nullable: false,
            has_default: true,
        };
        assert_eq!(insert_field_type(&col, &HashMap::new()), "Option<String>");
    }

    #[test]
    fn number_type_mapping() {
        assert_eq!(number_type("SERIAL"), "i32");
        assert_eq!(number_type("INTEGER"), "i32");
        assert_eq!(number_type("SMALLINT"), "i32");
        assert_eq!(number_type("BIGINT"), "i64");
        assert_eq!(number_type("BIGSERIAL"), "i64");
        assert_eq!(number_type("REAL"), "f64");
        assert_eq!(number_type("DOUBLE PRECISION"), "f64");
        assert_eq!(number_type("NUMERIC"), "f64");
    }

    #[test]
    fn date_type_mapping() {
        assert_eq!(date_type("TIMESTAMP"), "chrono::NaiveDateTime");
        assert_eq!(date_type("DATETIME"), "chrono::NaiveDateTime");
        assert_eq!(
            date_type("TIMESTAMP WITHOUT TIME ZONE"),
            "chrono::NaiveDateTime"
        );
        assert_eq!(date_type("DATE"), "chrono::NaiveDate");
        assert_eq!(date_type("TIME"), "chrono::NaiveTime");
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
        overrides.insert("uuid".to_string(), "uuid::Uuid".to_string());
        overrides.insert("numeric".to_string(), "rust_decimal::Decimal".to_string());
        overrides.insert("timestamp".to_string(), "string".to_string());
        overrides.insert("jsonb".to_string(), "String".to_string());

        let content = SerdeStructGenerator.generate_schema_file(&ir, &overrides);
        assert!(content.contains("pub id: uuid::Uuid,"));
        assert!(content.contains("pub amount: rust_decimal::Decimal,"));
        assert!(content.contains("pub issued_at: String,"));
        assert!(content.contains("pub payload: Option<String>,"));
        assert!(content.contains("pub tags: Vec<uuid::Uuid>,"));
        assert!(!content.contains("use chrono;"));
        assert!(!content.contains("use serde_json;"));
    }
}
