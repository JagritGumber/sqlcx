//! Safe identifier escaping for reserved keywords across TypeScript, Rust,
//! Python, and Go code generators.

use crate::utils::escape_string;

// -- Rust ---------------------------------------------------------------------

const RUST_STRICT_AND_RESERVED: &[&str] = &[
    "abstract", "as", "async", "await", "become", "box", "break", "const", "continue", "crate",
    "do", "dyn", "else", "enum", "extern", "false", "final", "fn", "for", "gen", "if", "impl",
    "in", "let", "loop", "macro", "match", "mod", "move", "mut", "override", "priv", "pub", "ref",
    "return", "self", "Self", "static", "struct", "super", "trait", "true", "try", "type",
    "typeof", "unsafe", "unsized", "use", "virtual", "where", "while", "yield",
];

/// Keywords that Rust does not permit in raw-identifier (`r#...`) form.
const RUST_NON_RAW_KEYWORDS: &[&str] = &["self", "Self", "super", "crate"];

/// Escape an identifier for Rust (struct field, function name, or local variable).
/// Uses `r#ident` for standard Rust keywords and appends `_` for keywords that
/// cannot be raw identifiers (`self`, `Self`, `super`, `crate`) or invalid forms.
pub fn escape_rust_ident(name: &str) -> String {
    let cleaned = sanitize_ascii_ident(name);
    if RUST_NON_RAW_KEYWORDS.contains(&cleaned.as_str()) {
        return format!("{cleaned}_");
    }
    if RUST_STRICT_AND_RESERVED.contains(&cleaned.as_str()) {
        return format!("r#{cleaned}");
    }
    cleaned
}

/// Escape a Rust parameter name, also avoiding collisions with reserved driver
/// connection argument names (such as `pool` or `client`).
pub fn escape_rust_param_ident(name: &str, reserved_conn_param: &str) -> String {
    let escaped = escape_rust_ident(name);
    if escaped == reserved_conn_param {
        format!("{escaped}_")
    } else {
        escaped
    }
}

/// Escape a PascalCase Rust type identifier (only `Self` collides with a keyword).
pub fn escape_rust_type_ident(pascal_name: &str) -> String {
    if pascal_name == "Self" {
        "Self_".to_string()
    } else if pascal_name.starts_with(|c: char| c.is_ascii_digit()) {
        format!("T{pascal_name}")
    } else {
        pascal_name.to_string()
    }
}

/// Returns true when `escape_rust_ident(name)` produces a field name whose
/// serialized/column name differs from `name` (i.e. not a `r#` raw ident and not equal),
/// requiring `#[serde(rename = "...")]` / `#[sqlx(rename = "...")]`.
pub fn rust_ident_needs_rename(raw_name: &str) -> bool {
    let escaped = escape_rust_ident(raw_name);
    let stripped = escaped.strip_prefix("r#").unwrap_or(&escaped);
    stripped != raw_name
}

// -- Python -------------------------------------------------------------------

const PYTHON_KEYWORDS: &[&str] = &[
    "False", "None", "True", "and", "as", "assert", "async", "await", "break", "class", "continue",
    "def", "del", "elif", "else", "except", "finally", "for", "from", "global", "if", "import",
    "in", "is", "lambda", "nonlocal", "not", "or", "pass", "raise", "return", "try", "while",
    "with", "yield",
];

pub fn is_python_keyword(name: &str) -> bool {
    PYTHON_KEYWORDS.contains(&name)
}

/// Escape an identifier for Python (field name, parameter, or function name).
/// Appends `_` to Python keywords and normalizes non-identifier characters.
pub fn escape_python_ident(name: &str) -> String {
    let cleaned = sanitize_ascii_ident(name);
    if is_python_keyword(&cleaned) {
        format!("{cleaned}_")
    } else {
        cleaned
    }
}

/// Escape a PascalCase Python class identifier.
pub fn escape_python_type_ident(pascal_name: &str) -> String {
    if is_python_keyword(pascal_name) {
        format!("{pascal_name}_")
    } else if pascal_name.starts_with(|c: char| c.is_ascii_digit()) {
        format!("T{pascal_name}")
    } else {
        pascal_name.to_string()
    }
}

// -- Go -----------------------------------------------------------------------

const GO_KEYWORDS: &[&str] = &[
    "break",
    "case",
    "chan",
    "const",
    "continue",
    "default",
    "defer",
    "else",
    "fallthrough",
    "for",
    "func",
    "go",
    "goto",
    "if",
    "import",
    "interface",
    "map",
    "package",
    "range",
    "return",
    "select",
    "struct",
    "switch",
    "type",
    "var",
];

pub fn is_go_keyword(name: &str) -> bool {
    GO_KEYWORDS.contains(&name)
}

/// Escape a Go parameter or local variable identifier.
/// Escapes Go reserved keywords as well as `ctx` (which collides with the
/// generated `ctx context.Context` argument).
pub fn escape_go_param_ident(name: &str) -> String {
    let cleaned = sanitize_ascii_ident(name);
    if is_go_keyword(&cleaned) || cleaned == "ctx" {
        format!("{cleaned}_")
    } else {
        cleaned
    }
}

/// Escape an exported Go struct field or type name (PascalCase).
pub fn escape_go_exported_ident(pascal_name: &str) -> String {
    if pascal_name.is_empty() {
        return "Field".to_string();
    }
    if pascal_name.starts_with(|c: char| c.is_ascii_digit()) {
        format!("F{pascal_name}")
    } else {
        pascal_name.to_string()
    }
}

// -- TypeScript ---------------------------------------------------------------

const TS_RESERVED_KEYWORDS: &[&str] = &[
    "arguments",
    "await",
    "break",
    "case",
    "catch",
    "class",
    "const",
    "continue",
    "debugger",
    "default",
    "delete",
    "do",
    "else",
    "enum",
    "eval",
    "export",
    "extends",
    "false",
    "finally",
    "for",
    "function",
    "if",
    "implements",
    "import",
    "in",
    "instanceof",
    "interface",
    "let",
    "new",
    "null",
    "package",
    "private",
    "protected",
    "public",
    "return",
    "static",
    "super",
    "switch",
    "this",
    "throw",
    "true",
    "try",
    "typeof",
    "var",
    "void",
    "while",
    "with",
    "yield",
];

pub fn is_ts_keyword(name: &str) -> bool {
    TS_RESERVED_KEYWORDS.contains(&name)
}

/// Escape a TypeScript function or variable identifier.
pub fn escape_ts_ident(name: &str) -> String {
    let cleaned = sanitize_ascii_ident(name);
    if is_ts_keyword(&cleaned) {
        format!("{cleaned}_")
    } else {
        cleaned
    }
}

fn is_valid_js_unquoted_ident(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_' || first == '$')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
}

/// Format a TypeScript interface property declaration key.
/// Regular identifiers stay bare (`id`); reserved keywords and non-identifier
/// names are quoted (`"default"`, `"class"`, `"foo-bar"`).
pub fn ts_prop_name(name: &str) -> String {
    if is_valid_js_unquoted_ident(name) && !is_ts_keyword(name) {
        name.to_string()
    } else {
        format!("\"{}\"", escape_string(name))
    }
}

/// Format a TypeScript property access expression on an object variable.
/// Regular identifiers use dot access (`params.id`); reserved keywords and
/// non-identifier names use bracket access (`params["default"]`).
pub fn ts_prop_access(obj: &str, prop: &str) -> String {
    if is_valid_js_unquoted_ident(prop) && !is_ts_keyword(prop) {
        format!("{obj}.{prop}")
    } else {
        format!("{obj}[\"{}\"]", escape_string(prop))
    }
}

// -- Shared helper ------------------------------------------------------------

fn sanitize_ascii_ident(name: &str) -> String {
    if name.is_empty() {
        return "_".to_string();
    }
    let mut out = String::with_capacity(name.len() + 1);
    for (i, ch) in name.chars().enumerate() {
        if i == 0 && ch.is_ascii_digit() {
            out.push('_');
        }
        if ch.is_ascii_alphanumeric() || ch == '_' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rust_keyword_escaping_uses_raw_ident_and_handles_non_raw_keywords() {
        assert_eq!(escape_rust_ident("type"), "r#type");
        assert_eq!(escape_rust_ident("match"), "r#match");
        assert_eq!(escape_rust_ident("in"), "r#in");
        assert_eq!(escape_rust_ident("async"), "r#async");
        assert_eq!(escape_rust_ident("gen"), "r#gen");
        assert_eq!(escape_rust_ident("self"), "self_");
        assert_eq!(escape_rust_ident("super"), "super_");
        assert_eq!(escape_rust_ident("crate"), "crate_");
        assert_eq!(escape_rust_ident("email"), "email");
        assert!(!rust_ident_needs_rename("type"));
        assert!(rust_ident_needs_rename("self"));
        assert_eq!(escape_rust_param_ident("pool", "pool"), "pool_");
        assert_eq!(escape_rust_param_ident("type", "pool"), "r#type");
        assert_eq!(escape_rust_type_ident("Self"), "Self_");
    }

    #[test]
    fn python_keyword_escaping_appends_underscore() {
        assert_eq!(escape_python_ident("from"), "from_");
        assert_eq!(escape_python_ident("class"), "class_");
        assert_eq!(escape_python_ident("return"), "return_");
        assert_eq!(escape_python_ident("global"), "global_");
        assert_eq!(escape_python_ident("async"), "async_");
        assert_eq!(escape_python_ident("email"), "email");
        assert_eq!(escape_python_ident("123col"), "_123col");
    }

    #[test]
    fn go_param_escaping_handles_keywords_and_receiver_collisions() {
        assert_eq!(escape_go_param_ident("type"), "type_");
        assert_eq!(escape_go_param_ident("range"), "range_");
        assert_eq!(escape_go_param_ident("select"), "select_");
        assert_eq!(escape_go_param_ident("default"), "default_");
        assert_eq!(escape_go_param_ident("map"), "map_");
        assert_eq!(escape_go_param_ident("ctx"), "ctx_");
        assert_eq!(escape_go_param_ident("user_id"), "user_id");
    }

    #[test]
    fn ts_keyword_escaping_handles_functions_and_properties() {
        assert_eq!(escape_ts_ident("delete"), "delete_");
        assert_eq!(escape_ts_ident("import"), "import_");
        assert_eq!(escape_ts_ident("default"), "default_");
        assert_eq!(escape_ts_ident("getUser"), "getUser");

        assert_eq!(ts_prop_name("id"), "id");
        assert_eq!(ts_prop_name("default"), "\"default\"");
        assert_eq!(ts_prop_name("class"), "\"class\"");
        assert_eq!(ts_prop_access("params", "id"), "params.id");
        assert_eq!(ts_prop_access("params", "default"), "params[\"default\"]");
    }

    #[test]
    fn reserved_keyword_columns_and_params_emit_safe_code_across_all_targets() {
        use crate::config::TargetConfig;
        use crate::generator::resolve_language;
        use crate::ir::SqlcxIR;
        use crate::parser::DatabaseParser;
        use crate::parser::postgres::PostgresParser;
        use std::collections::HashMap;

        let schema = r#"
CREATE TABLE "match" (
  id SERIAL PRIMARY KEY,
  "type" TEXT NOT NULL,
  "from" TEXT NOT NULL,
  "default" TEXT,
  "range" INTEGER NOT NULL,
  "self" TEXT NOT NULL
);
"#;
        let queries_sql = r#"
-- name: Delete :one
SELECT id, "type", "from", "default", "range", "self"
FROM "match"
WHERE "type" = $1 AND "from" = $2 AND "range" = $3 AND "default" = $4;
"#;
        let parser = PostgresParser::new();
        let (tables, enums) = parser.parse_schema(schema).unwrap();
        let queries = parser
            .parse_queries(queries_sql, &tables, &enums, "queries/match.sql")
            .unwrap();
        let ir = SqlcxIR {
            tables,
            queries,
            enums,
        };

        // TypeScript
        let ts_files = resolve_language("typescript", "typebox", "pg")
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
        let ts_q = &ts_files
            .iter()
            .find(|f| f.path == "match.queries.ts")
            .unwrap()
            .content;
        assert!(ts_q.contains("export async function delete_("), "{ts_q}");
        assert!(ts_q.contains("\"default\": string | null;"), "{ts_q}");
        assert!(ts_q.contains("params[\"default\"]"), "{ts_q}");

        // Rust
        let rs_files = resolve_language("rust", "serde", "sqlx")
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
        let rs_models = &rs_files
            .iter()
            .find(|f| f.path == "models.rs")
            .unwrap()
            .content;
        assert!(rs_models.contains("pub r#type: String,"), "{rs_models}");
        assert!(
            rs_models.contains("#[serde(rename = \"self\")]"),
            "{rs_models}"
        );
        assert!(
            rs_models.contains("#[sqlx(rename = \"self\")]"),
            "{rs_models}"
        );
        assert!(rs_models.contains("pub self_: String,"), "{rs_models}");
        let rs_q = &rs_files
            .iter()
            .find(|f| f.path == "match_queries.rs")
            .unwrap()
            .content;
        assert!(rs_q.contains("pub r#type: String,"), "{rs_q}");
        assert!(rs_q.contains("r#type: &str"), "{rs_q}");
        assert!(rs_q.contains(".bind(r#type)"), "{rs_q}");

        // Python (Pydantic + asyncpg)
        let py_files = resolve_language("python", "pydantic", "asyncpg")
            .unwrap()
            .generate(
                &ir,
                &TargetConfig {
                    language: "python".to_string(),
                    out: "./out".to_string(),
                    schema: "pydantic".to_string(),
                    driver: "asyncpg".to_string(),
                    overrides: HashMap::new(),
                },
            )
            .unwrap();
        let py_models = &py_files
            .iter()
            .find(|f| f.path == "models.py")
            .unwrap()
            .content;
        assert!(
            py_models.contains("from pydantic import BaseModel, ConfigDict, Field"),
            "{py_models}"
        );
        assert!(
            py_models.contains("from_: str = Field(alias=\"from\")"),
            "{py_models}"
        );
        let py_q = &py_files
            .iter()
            .find(|f| f.path == "match_queries.py")
            .unwrap()
            .content;
        assert!(py_q.contains("    from_: str"), "{py_q}");
        assert!(py_q.contains("params.from_"), "{py_q}");
        assert!(py_q.contains("from_=row[\"from\"]"), "{py_q}");

        // Go
        let go_files = resolve_language("go", "structs", "database-sql")
            .unwrap()
            .generate(
                &ir,
                &TargetConfig {
                    language: "go".to_string(),
                    out: "./out".to_string(),
                    schema: "structs".to_string(),
                    driver: "database-sql".to_string(),
                    overrides: HashMap::new(),
                },
            )
            .unwrap();
        let go_q = &go_files
            .iter()
            .find(|f| f.path == "match.queries.go")
            .unwrap()
            .content;
        assert!(
            go_q.contains(
                "ctx context.Context, type_ string, from string, range_ int64, default_ string"
            ),
            "{go_q}"
        );
        assert!(
            go_q.contains("deleteSQL, type_, from, range_, default_"),
            "{go_q}"
        );
    }
}
