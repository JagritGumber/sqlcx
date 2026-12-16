use std::collections::HashMap;

use crate::error::Result;
use crate::generator::enums::{dedup_values, resolve_standalone_enum_names, safe_pascal_type_base};
use crate::generator::{GeneratedFile, SchemaGenerator};
use crate::ir::{ColumnDef, EnumDef, JsonShape, Overrides, SqlType, SqlTypeCategory, SqlcxIR};
use crate::utils::{escape_string, pascal_case};

const ZOD_V3_RESERVED: &[&str] = &["z"];

pub struct ZodV3Generator;

// ── Type mapping ──────────────────────────────────────────────────────────────

fn json_shape_to_zod(shape: &JsonShape) -> String {
    match shape {
        JsonShape::String => "z.string()".to_string(),
        JsonShape::Number => "z.number()".to_string(),
        JsonShape::Boolean => "z.boolean()".to_string(),
        JsonShape::Object { fields } => {
            // Sort keys for deterministic output
            let mut entries: Vec<_> = fields.iter().collect();
            entries.sort_by_key(|(k, _)| k.as_str());
            let inner = entries
                .iter()
                .map(|(key, val)| {
                    format!("  \"{}\": {}", escape_string(key), json_shape_to_zod(val))
                })
                .collect::<Vec<_>>()
                .join(",\n");
            format!("z.object({{\n{}\n}})", inner)
        }
        JsonShape::Array { element } => {
            format!("z.array({})", json_shape_to_zod(element))
        }
        JsonShape::Nullable { inner } => {
            format!("{}.nullable()", json_shape_to_zod(inner))
        }
    }
}

pub fn zod_type(sql_type: &SqlType, overrides: &Overrides) -> String {
    zod_type_with_enums(sql_type, overrides, &HashMap::new())
}

fn zod_type_with_enums(
    sql_type: &SqlType,
    overrides: &Overrides,
    enum_names: &HashMap<String, String>,
) -> String {
    // Check overrides first
    if let Some(override_type) = overrides.get(&sql_type.normalized) {
        return match override_type.as_str() {
            "string" => "z.string()".to_string(),
            "number" => "z.number()".to_string(),
            "boolean" => "z.boolean()".to_string(),
            other => format!("z.unknown() /* override: {} */", other),
        };
    }

    // Inline @enum annotation takes precedence
    if let Some(enum_values) = &sql_type.enum_values {
        let deduped = dedup_values(enum_values);
        if deduped.is_empty() {
            return "z.never()".to_string();
        }
        let literals = deduped
            .iter()
            .map(|v| format!("\"{}\"", escape_string(v)))
            .collect::<Vec<_>>()
            .join(", ");
        return format!("z.enum([{}])", literals);
    }

    // Inline @json annotation takes precedence over generic json category
    if let Some(json_shape) = &sql_type.json_shape {
        return json_shape_to_zod(json_shape);
    }

    // Array type
    if let Some(element_type) = &sql_type.element_type {
        return format!(
            "z.array({})",
            zod_type_with_enums(element_type, overrides, enum_names)
        );
    }

    match &sql_type.category {
        SqlTypeCategory::String => "z.string()".to_string(),
        SqlTypeCategory::Number => "z.number()".to_string(),
        SqlTypeCategory::Boolean => "z.boolean()".to_string(),
        SqlTypeCategory::Date => "z.date()".to_string(),
        SqlTypeCategory::Json => "z.unknown()".to_string(),
        SqlTypeCategory::Uuid => "z.string().uuid()".to_string(),
        // z.instanceof is available in Zod v3 (removed in v4)
        SqlTypeCategory::Binary => "z.instanceof(Uint8Array)".to_string(),
        SqlTypeCategory::Enum => {
            if let Some(enum_name) = &sql_type.enum_name {
                enum_names
                    .get(&enum_name.to_lowercase())
                    .cloned()
                    .unwrap_or_else(|| safe_pascal_type_base(enum_name))
            } else {
                "z.string()".to_string()
            }
        }
        SqlTypeCategory::Unknown => "z.unknown()".to_string(),
    }
}

pub fn select_column(col: &ColumnDef, overrides: &Overrides) -> String {
    select_column_with_enums(col, overrides, &HashMap::new())
}

fn select_column_with_enums(
    col: &ColumnDef,
    overrides: &Overrides,
    enum_names: &HashMap<String, String>,
) -> String {
    let base = zod_type_with_enums(&col.sql_type, overrides, enum_names);
    if col.nullable {
        format!("{}.nullable()", base)
    } else {
        base
    }
}

pub fn insert_column(col: &ColumnDef, overrides: &Overrides) -> String {
    insert_column_with_enums(col, overrides, &HashMap::new())
}

fn insert_column_with_enums(
    col: &ColumnDef,
    overrides: &Overrides,
    enum_names: &HashMap<String, String>,
) -> String {
    let base = zod_type_with_enums(&col.sql_type, overrides, enum_names);
    if col.has_default {
        if col.nullable {
            format!("{}.nullable().optional()", base)
        } else {
            format!("{}.optional()", base)
        }
    } else if col.nullable {
        format!("{}.nullable().optional()", base)
    } else {
        base
    }
}

fn object_body(
    columns: &[ColumnDef],
    overrides: &Overrides,
    enum_names: &HashMap<String, String>,
    mapper: fn(&ColumnDef, &Overrides, &HashMap<String, String>) -> String,
) -> String {
    let fields = columns
        .iter()
        .map(|col| {
            format!(
                "  \"{}\": {}",
                escape_string(&col.name),
                mapper(col, overrides, enum_names)
            )
        })
        .collect::<Vec<_>>()
        .join(",\n");
    format!("{{\n{}\n}}", fields)
}

// ── Generator ─────────────────────────────────────────────────────────────────

fn generate_imports() -> String {
    "import { z } from \"zod\";".to_string()
}

fn generate_enum_schema(enum_def: &EnumDef, resolved_name: &str) -> String {
    let deduped = dedup_values(&enum_def.values);
    if deduped.is_empty() {
        return format!("export const {} = z.never();", resolved_name);
    }
    let literals = deduped
        .iter()
        .map(|v| format!("\"{}\"", escape_string(v)))
        .collect::<Vec<_>>()
        .join(", ");
    format!("export const {} = z.enum([{}]);", resolved_name, literals)
}

fn generate_select_schema(
    table: &crate::ir::TableDef,
    overrides: &Overrides,
    enum_names: &HashMap<String, String>,
) -> String {
    let name = format!("Select{}", pascal_case(&table.name));
    let body = object_body(
        &table.columns,
        overrides,
        enum_names,
        select_column_with_enums,
    );
    format!("export const {} = z.object({});", name, body)
}

fn generate_insert_schema(
    table: &crate::ir::TableDef,
    overrides: &Overrides,
    enum_names: &HashMap<String, String>,
) -> String {
    let name = format!("Insert{}", pascal_case(&table.name));
    let body = object_body(
        &table.columns,
        overrides,
        enum_names,
        insert_column_with_enums,
    );
    format!("export const {} = z.object({});", name, body)
}

fn generate_type_alias(name: &str, schema_var_name: &str) -> String {
    format!(
        "export type {} = z.infer<typeof {}>;",
        name, schema_var_name
    )
}

impl ZodV3Generator {
    pub fn generate_schema_file(&self, ir: &SqlcxIR, overrides: &Overrides) -> String {
        let mut parts: Vec<String> = Vec::new();
        let table_names = ir.tables.iter().flat_map(|t| {
            let p = pascal_case(&t.name);
            [format!("Select{p}"), format!("Insert{p}")]
        });
        let enum_names = resolve_standalone_enum_names(ir, ZOD_V3_RESERVED, table_names);

        parts.push(generate_imports());

        for enum_def in &ir.enums {
            let resolved = enum_names
                .get(&enum_def.name.to_lowercase())
                .map(String::as_str)
                .unwrap_or(&enum_def.name);
            parts.push(generate_enum_schema(enum_def, resolved));
        }

        for table in &ir.tables {
            parts.push(generate_select_schema(table, overrides, &enum_names));
            parts.push(generate_insert_schema(table, overrides, &enum_names));
        }

        for table in &ir.tables {
            let select_name = format!("Select{}", pascal_case(&table.name));
            let insert_name = format!("Insert{}", pascal_case(&table.name));
            parts.push(generate_type_alias(&select_name, &select_name));
            parts.push(generate_type_alias(&insert_name, &insert_name));
        }

        for enum_def in &ir.enums {
            let resolved = enum_names
                .get(&enum_def.name.to_lowercase())
                .map(String::as_str)
                .unwrap_or(&enum_def.name);
            parts.push(generate_type_alias(resolved, resolved));
        }

        parts.join("\n\n") + "\n"
    }
}

impl SchemaGenerator for ZodV3Generator {
    fn generate(&self, ir: &SqlcxIR, overrides: &Overrides) -> Result<GeneratedFile> {
        Ok(GeneratedFile {
            path: "schema.ts".to_string(),
            content: self.generate_schema_file(ir, overrides),
        })
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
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
    fn generates_zod_v3_schema() {
        let ir = parse_fixture_ir();
        let gen_ = ZodV3Generator;
        let file = gen_.generate(&ir, &HashMap::new()).unwrap();
        assert!(file.content.contains("import { z } from \"zod\""));
        assert!(file.content.contains("z.enum(["));
        insta::assert_snapshot!("zod_v3_schema", file.content);
    }
}
