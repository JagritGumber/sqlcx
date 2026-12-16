//! Shared collision-safe enum naming and variant sanitization across
//! TypeScript, Rust, Python, and Go emitters.

use std::collections::{HashMap, HashSet};

use crate::ir::{Overrides, SqlType, SqlTypeCategory, SqlcxIR};
use crate::utils::pascal_case;

/// Convert a raw SQL enum or identifier name into a valid PascalCase type base
/// name (prefixing `E` when the identifier starts with a digit or is empty).
pub fn safe_pascal_type_base(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let pascal = pascal_case(&cleaned);
    if pascal.is_empty() {
        "EnumValue".to_string()
    } else if pascal.starts_with(|c: char| c.is_ascii_digit()) {
        format!("E{pascal}")
    } else {
        pascal
    }
}

/// Allocate a collision-free type name against `taken` (which already contains
/// reserved identifiers, imports, and generated table struct/model names).
pub fn allocate_enum_type_name(raw: &str, taken: &mut HashSet<String>) -> String {
    let base = safe_pascal_type_base(raw);
    if taken.insert(base.clone()) {
        return base;
    }
    let with_suffix = format!("{base}Enum");
    if taken.insert(with_suffix.clone()) {
        return with_suffix;
    }
    let mut n = 2usize;
    loop {
        let candidate = format!("{with_suffix}{n}");
        if taken.insert(candidate.clone()) {
            return candidate;
        }
        n += 1;
    }
}

/// Resolve collision-safe type names for all standalone `ir.enums`, returning
/// a map from lowercase SQL enum name to target type name.
pub fn resolve_standalone_enum_names(
    ir: &SqlcxIR,
    reserved: &[&str],
    table_type_names: impl IntoIterator<Item = String>,
) -> HashMap<String, String> {
    let mut taken: HashSet<String> = reserved.iter().map(|s| (*s).to_string()).collect();
    taken.extend(table_type_names);

    let mut map = HashMap::new();
    for enum_def in &ir.enums {
        let key = enum_def.name.to_lowercase();
        let resolved = allocate_enum_type_name(&enum_def.name, &mut taken);
        map.insert(key, resolved);
    }
    map
}

/// Descriptor for an inline column enum (`-- @enum(...)` or MySQL `ENUM(...)`)
/// emitted as a named type in Rust and Go.
#[derive(Debug, Clone)]
pub struct InlineEnumSpec {
    pub table_name: String,
    pub column_name: String,
    pub type_name: String,
    pub values: Vec<String>,
}

/// Check if a column's type (or array element type) has non-empty inline `enum_values`
/// and no active custom type override.
pub fn extract_inline_enum_values<'a>(
    sql_type: &'a SqlType,
    overrides: &Overrides,
) -> Option<&'a [String]> {
    if crate::generator::find_type_override(sql_type, overrides).is_some() {
        return None;
    }
    if let Some(elem) = &sql_type.element_type {
        return extract_inline_enum_values(elem, overrides);
    }
    if sql_type.category == SqlTypeCategory::Enum
        && sql_type.enum_name.is_none()
        && let Some(vals) = &sql_type.enum_values
        && !vals.is_empty()
    {
        return Some(vals.as_slice());
    }
    None
}

#[derive(Debug, Clone)]
pub struct ResolvedEnums {
    pub standalone: HashMap<String, String>,
    pub inline_map: HashMap<(String, String), String>,
    pub inline_specs: Vec<InlineEnumSpec>,
}

/// Resolve collision-safe names for both standalone `ir.enums` and inline column
/// enums (`-- @enum(...)` / MySQL `ENUM(...)`) for targets that emit named types
/// for inline enums (Rust, Go).
pub fn resolve_all_enum_names(
    ir: &SqlcxIR,
    overrides: &Overrides,
    reserved: &[&str],
    table_type_names: impl IntoIterator<Item = String>,
) -> ResolvedEnums {
    let mut taken: HashSet<String> = reserved.iter().map(|s| (*s).to_string()).collect();
    taken.extend(table_type_names);

    let mut standalone = HashMap::new();
    for enum_def in &ir.enums {
        let key = enum_def.name.to_lowercase();
        let resolved = allocate_enum_type_name(&enum_def.name, &mut taken);
        standalone.insert(key, resolved);
    }

    let mut inline_map = HashMap::new();
    let mut inline_specs = Vec::new();
    for table in &ir.tables {
        for col in &table.columns {
            if let Some(vals) = extract_inline_enum_values(&col.sql_type, overrides) {
                let raw_name = format!("{}_{}", table.name, col.name);
                let type_name = allocate_enum_type_name(&raw_name, &mut taken);
                let key = (table.name.clone(), col.name.clone());
                inline_map.insert(key, type_name.clone());
                inline_specs.push(InlineEnumSpec {
                    table_name: table.name.clone(),
                    column_name: col.name.clone(),
                    type_name,
                    values: dedup_values(vals),
                });
            }
        }
    }

    ResolvedEnums {
        standalone,
        inline_map,
        inline_specs,
    }
}

/// Deduplicate enum string values while preserving declaration order.
pub fn dedup_values(values: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(values.len());
    for v in values {
        if seen.insert(v.as_str()) {
            out.push(v.clone());
        }
    }
    out
}

/// Sanitize enum values into collision-free PascalCase identifiers (for Rust
/// enum variants and Go enum constant suffixes).
pub fn sanitize_pascal_variants(values: &[String], reserved_variants: &[&str]) -> Vec<String> {
    let reserved: HashSet<&str> = reserved_variants.iter().copied().collect();
    let mut used = HashSet::new();
    let mut out = Vec::with_capacity(values.len());

    for raw in values {
        let cleaned: String = raw
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect();
        let mut base = pascal_case(&cleaned);
        if base.is_empty() {
            base = "Empty".to_string();
        } else if base.starts_with(|c: char| c.is_ascii_digit()) {
            base = format!("V{base}");
        }
        if reserved.contains(base.as_str()) {
            base.push('_');
        }

        let mut candidate = base.clone();
        let mut suffix = 2usize;
        while !used.insert(candidate.clone()) {
            candidate = format!("{base}{suffix}");
            suffix += 1;
        }
        out.push(candidate);
    }

    out
}

/// Sanitize enum values into collision-free SCREAMING_SNAKE_CASE identifiers
/// (for Python `class Foo(str, Enum)` members).
pub fn sanitize_screaming_variants(values: &[String], reserved_variants: &[&str]) -> Vec<String> {
    let reserved: HashSet<&str> = reserved_variants.iter().copied().collect();
    let mut used = HashSet::new();
    let mut out = Vec::with_capacity(values.len());

    for raw in values {
        let mut buf = String::new();
        let mut prev_underscore = false;
        for ch in raw.chars() {
            if ch.is_ascii_alphanumeric() {
                buf.push(ch.to_ascii_uppercase());
                prev_underscore = false;
            } else if !prev_underscore && !buf.is_empty() {
                buf.push('_');
                prev_underscore = true;
            }
        }
        while buf.ends_with('_') {
            buf.pop();
        }

        let mut base = if buf.is_empty() {
            "EMPTY".to_string()
        } else if buf.starts_with(|c: char| c.is_ascii_digit()) {
            format!("_{buf}")
        } else {
            buf
        };

        if reserved.contains(base.as_str()) {
            base.push('_');
        }

        let mut candidate = base.clone();
        let mut suffix = 2usize;
        while !used.insert(candidate.clone()) {
            candidate = format!("{base}_{suffix}");
            suffix += 1;
        }
        out.push(candidate);
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::TargetConfig;
    use crate::generator::resolve_language;
    use crate::ir::SqlcxIR;
    use crate::parser::DatabaseParser;
    use crate::parser::postgres::PostgresParser;

    #[test]
    fn sanitizes_and_deduplicates_variants_for_pascal_and_screaming() {
        let vals = vec![
            "in-progress".to_string(),
            "in_progress".to_string(),
            "1st-class".to_string(),
            "self".to_string(),
            "".to_string(),
            "a/b+c".to_string(),
        ];
        let pascal = sanitize_pascal_variants(&vals, &["Self"]);
        assert_eq!(
            pascal,
            vec![
                "InProgress",
                "InProgress2",
                "V1stClass",
                "Self_",
                "Empty",
                "ABC"
            ]
        );

        let screaming = sanitize_screaming_variants(&vals, &["CLASS"]);
        assert_eq!(
            screaming,
            vec![
                "IN_PROGRESS",
                "IN_PROGRESS_2",
                "_1ST_CLASS",
                "SELF",
                "EMPTY",
                "A_B_C"
            ]
        );
    }

    #[test]
    fn emits_collision_safe_typed_enums_across_ts_rust_python_and_go() {
        let schema = r#"
CREATE TYPE "type" AS ENUM ('in-progress', 'in_progress', '1st', 'active');
CREATE TYPE users AS ENUM ('free', 'pro');

CREATE TABLE users (
  id SERIAL PRIMARY KEY,
  kind "type" NOT NULL,
  tier users NOT NULL,
  -- @enum("admin", "read-only", "read_only")
  role TEXT NOT NULL
);
"#;
        let parser = PostgresParser::new();
        let (tables, enums) = parser.parse_schema(schema).unwrap();
        let ir = SqlcxIR {
            tables,
            queries: vec![],
            enums,
        };

        // TypeScript TypeBox: enum `type` avoids colliding with imported `Type`
        let ts_tb = resolve_language("typescript", "typebox", "pg")
            .unwrap()
            .generate(
                &ir,
                &TargetConfig {
                    language: "typescript".to_string(),
                    out: "./out".to_string(),
                    schema: "typebox".to_string(),
                    driver: "pg".to_string(),
                    overrides: HashMap::new(),
                },
            )
            .unwrap();
        let tb_schema = &ts_tb
            .iter()
            .find(|f| f.path == "schema.ts")
            .unwrap()
            .content;
        assert!(
            tb_schema.contains("export const TypeEnum = Type.Union("),
            "{tb_schema}"
        );
        assert!(tb_schema.contains("\"kind\": TypeEnum,"), "{tb_schema}");
        assert!(
            tb_schema.contains("export const Users = Type.Union("),
            "{tb_schema}"
        );
        assert!(
            tb_schema.contains("\"role\": Type.Union([Type.Literal(\"admin\")"),
            "{tb_schema}"
        );

        // TypeScript Zod v4: enum `type` is safe (`Type`), inline `@enum` uses z.enum
        let ts_zod = resolve_language("typescript", "zod", "pg")
            .unwrap()
            .generate(
                &ir,
                &TargetConfig {
                    language: "typescript".to_string(),
                    out: "./out".to_string(),
                    schema: "zod".to_string(),
                    driver: "pg".to_string(),
                    overrides: HashMap::new(),
                },
            )
            .unwrap();
        let zod_schema = &ts_zod
            .iter()
            .find(|f| f.path == "schema.ts")
            .unwrap()
            .content;
        assert!(
            zod_schema.contains("export const Type = z.enum(["),
            "{zod_schema}"
        );
        assert!(
            zod_schema.contains("\"role\": z.enum([\"admin\", \"read-only\", \"read_only\"])"),
            "{zod_schema}"
        );

        // Rust Serde: enum `users` avoids colliding with `pub struct Users`, inline `@enum` emits `UsersRole`
        let rs = resolve_language("rust", "serde", "sqlx")
            .unwrap()
            .generate(
                &ir,
                &TargetConfig {
                    language: "rust".to_string(),
                    out: "./out".to_string(),
                    schema: "serde".to_string(),
                    driver: "sqlx".to_string(),
                    overrides: HashMap::new(),
                },
            )
            .unwrap();
        let rs_models = &rs.iter().find(|f| f.path == "models.rs").unwrap().content;
        assert!(rs_models.contains("pub enum UsersEnum {"), "{rs_models}");
        assert!(rs_models.contains("pub enum UsersRole {"), "{rs_models}");
        assert!(rs_models.contains("InProgress,"), "{rs_models}");
        assert!(rs_models.contains("InProgress2,"), "{rs_models}");
        assert!(rs_models.contains("V1st,"), "{rs_models}");
        assert!(rs_models.contains("pub kind: Type,"), "{rs_models}");
        assert!(rs_models.contains("pub tier: UsersEnum,"), "{rs_models}");
        assert!(rs_models.contains("pub role: UsersRole,"), "{rs_models}");

        // Python Pydantic: deduplicates IN_PROGRESS and IN_PROGRESS_2, uses Literal for inline @enum
        let py = resolve_language("python", "pydantic", "psycopg")
            .unwrap()
            .generate(
                &ir,
                &TargetConfig {
                    language: "python".to_string(),
                    out: "./out".to_string(),
                    schema: "pydantic".to_string(),
                    driver: "psycopg".to_string(),
                    overrides: HashMap::new(),
                },
            )
            .unwrap();
        let py_models = &py.iter().find(|f| f.path == "models.py").unwrap().content;
        assert!(
            py_models.contains("IN_PROGRESS = \"in-progress\""),
            "{py_models}"
        );
        assert!(
            py_models.contains("IN_PROGRESS_2 = \"in_progress\""),
            "{py_models}"
        );
        assert!(py_models.contains("_1ST = \"1st\""), "{py_models}");
        assert!(
            py_models.contains("role: Literal[\"admin\", \"read-only\", \"read_only\"]"),
            "{py_models}"
        );

        // Go Structs: enum `users` avoids colliding with `type Users struct`, emits Valid() and inline UsersRole
        let go = resolve_language("go", "structs", "pgx")
            .unwrap()
            .generate(
                &ir,
                &TargetConfig {
                    language: "go".to_string(),
                    out: "./out".to_string(),
                    schema: "structs".to_string(),
                    driver: "pgx".to_string(),
                    overrides: HashMap::new(),
                },
            )
            .unwrap();
        let go_models = &go.iter().find(|f| f.path == "models.go").unwrap().content;
        assert!(go_models.contains("type UsersEnum string"), "{go_models}");
        assert!(go_models.contains("type UsersRole string"), "{go_models}");
        assert!(go_models.contains("TypeInProgress "), "{go_models}");
        assert!(go_models.contains("TypeInProgress2 "), "{go_models}");
        assert!(
            go_models.contains("func (e UsersRole) Valid() bool"),
            "{go_models}"
        );
        assert!(go_models.contains("Tier UsersEnum"), "{go_models}");
        assert!(go_models.contains("Role UsersRole"), "{go_models}");
    }
}
