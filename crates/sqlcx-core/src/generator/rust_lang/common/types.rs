// SQL->Rust type mapping shared across Rust schema and driver generators.

use crate::generator::find_type_override;
use crate::ir::{ColumnDef, Overrides, ParamDef, SqlType, SqlTypeCategory};

/// Map a SQL type to its Rust type for query row and model structs.
pub fn rust_type(sql_type: &SqlType) -> String {
    rust_type_with_overrides(sql_type, &Overrides::new())
}

/// Map a SQL type to its Rust type, applying custom type overrides first.
pub fn rust_type_with_overrides(sql_type: &SqlType, overrides: &Overrides) -> String {
    if let Some(override_type) = find_type_override(sql_type, overrides) {
        return match override_type {
            "string" | "str" => "String".to_string(),
            "number" => "i64".to_string(),
            "int" => "i32".to_string(),
            "float" => "f64".to_string(),
            "boolean" | "bool" => "bool".to_string(),
            other => other.to_string(),
        };
    }

    if let Some(elem) = &sql_type.element_type {
        return format!("Vec<{}>", rust_type_with_overrides(elem, overrides));
    }

    match sql_type.category {
        SqlTypeCategory::String | SqlTypeCategory::Uuid | SqlTypeCategory::Enum => {
            "String".to_string()
        }
        SqlTypeCategory::Number => number_type(&sql_type.raw),
        SqlTypeCategory::Boolean => "bool".to_string(),
        SqlTypeCategory::Date => date_type(&sql_type.raw),
        SqlTypeCategory::Json => "serde_json::Value".to_string(),
        SqlTypeCategory::Binary => "Vec<u8>".to_string(),
        SqlTypeCategory::Unknown => "serde_json::Value".to_string(),
    }
}

pub fn number_type(raw: &str) -> String {
    let upper = raw.to_uppercase();
    if upper.contains("BIGINT") || upper.contains("BIGSERIAL") {
        "i64".to_string()
    } else if upper.contains("REAL")
        || upper.contains("FLOAT")
        || upper.contains("DOUBLE")
        || upper.contains("DECIMAL")
        || upper.contains("NUMERIC")
    {
        "f64".to_string()
    } else {
        "i32".to_string()
    }
}

pub fn date_type(raw: &str) -> String {
    let upper = raw.to_uppercase();
    if upper.contains("TIMESTAMP") || upper.contains("DATETIME") {
        "chrono::NaiveDateTime".to_string()
    } else if upper.contains("TIME") {
        "chrono::NaiveTime".to_string()
    } else {
        "chrono::NaiveDate".to_string()
    }
}

/// Build a field type for a return column: nullable -> `Option<T>`.
pub fn row_field_type(col: &ColumnDef) -> String {
    row_field_type_with_overrides(col, &Overrides::new())
}

/// Build a field type for a return column with custom overrides: nullable -> `Option<T>`.
pub fn row_field_type_with_overrides(col: &ColumnDef, overrides: &Overrides) -> String {
    let base = rust_type_with_overrides(&col.sql_type, overrides);
    if col.nullable && !base.starts_with("Option<") {
        format!("Option<{}>", base)
    } else {
        base
    }
}

/// Map a SQL type to its Rust function parameter type (using references).
pub fn param_type(sql_type: &SqlType) -> String {
    param_type_with_overrides(sql_type, &Overrides::new())
}

/// Map a SQL type to its Rust function parameter type with custom overrides.
pub fn param_type_with_overrides(sql_type: &SqlType, overrides: &Overrides) -> String {
    if let Some(elem) = &sql_type.element_type {
        let elem_ty = rust_type_with_overrides(elem, overrides);
        return format!("&[{elem_ty}]");
    }
    let base = rust_type_with_overrides(sql_type, overrides);
    match base.as_str() {
        "String" => "&str".to_string(),
        "Vec<u8>" => "&[u8]".to_string(),
        _ => base,
    }
}

/// Map a [`ParamDef`] to its Rust function parameter type, wrapping in `Option<...>`
/// when `param.nullable` is true (e.g. `sqlc.narg`).
pub fn param_type_for_def(param: &ParamDef, overrides: &Overrides) -> String {
    let base = param_type_with_overrides(&param.sql_type, overrides);
    if param.nullable && !base.starts_with("Option<") {
        format!("Option<{base}>")
    } else {
        base
    }
}

/// Map a [`ParamDef`] to an owned Rust struct field type (used by `:batchexec` params structs),
/// wrapping in `Option<...>` when `param.nullable` is true.
pub fn owned_param_type_for_def(param: &ParamDef, overrides: &Overrides) -> String {
    let base = rust_type_with_overrides(&param.sql_type, overrides);
    if param.nullable && !base.starts_with("Option<") {
        format!("Option<{base}>")
    } else {
        base
    }
}
