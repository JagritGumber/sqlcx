pub mod enums;
pub mod go;
pub mod keywords;
pub mod placeholders;
pub mod python;
pub mod rust_lang;
pub mod typescript;

use crate::config::TargetConfig;
use crate::error::Result;
use crate::ir::{Overrides, SqlType, SqlcxIR};

pub struct GeneratedFile {
    pub path: String,
    pub content: String,
}

pub trait SchemaGenerator {
    fn generate(&self, ir: &SqlcxIR, overrides: &Overrides) -> Result<GeneratedFile>;
}

pub trait DriverGenerator {
    fn generate(&self, ir: &SqlcxIR) -> Result<Vec<GeneratedFile>>;

    fn generate_with_overrides(
        &self,
        ir: &SqlcxIR,
        _overrides: &Overrides,
    ) -> Result<Vec<GeneratedFile>> {
        self.generate(ir)
    }
}

pub trait LanguagePlugin {
    fn generate(&self, ir: &SqlcxIR, config: &TargetConfig) -> Result<Vec<GeneratedFile>>;
}

/// Deterministic lookup for a custom type override in `overrides`.
/// Checks exact normalized match, exact raw match, then sorted case-insensitive matches.
pub(crate) fn find_type_override<'a>(
    sql_type: &SqlType,
    overrides: &'a Overrides,
) -> Option<&'a str> {
    if overrides.is_empty() {
        return None;
    }
    if let Some(val) = overrides.get(&sql_type.normalized) {
        return Some(val.as_str());
    }
    if let Some(val) = overrides.get(&sql_type.raw) {
        return Some(val.as_str());
    }
    let mut ci_norm: Vec<(&str, &str)> = overrides
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case(&sql_type.normalized))
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    if !ci_norm.is_empty() {
        ci_norm.sort_unstable_by_key(|(k, _)| *k);
        return Some(ci_norm[0].1);
    }
    let mut ci_raw: Vec<(&str, &str)> = overrides
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case(&sql_type.raw))
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    if !ci_raw.is_empty() {
        ci_raw.sort_unstable_by_key(|(k, _)| *k);
        return Some(ci_raw[0].1);
    }
    None
}

pub fn resolve_language(name: &str, schema: &str, driver: &str) -> Result<Box<dyn LanguagePlugin>> {
    match name {
        "typescript" => Ok(Box::new(typescript::TypeScriptPlugin::new(schema, driver)?)),
        "go" => Ok(Box::new(go::GoPlugin::new(schema, driver)?)),
        "rust" => Ok(Box::new(rust_lang::RustPlugin::new(schema, driver)?)),
        "python" => Ok(Box::new(python::PythonPlugin::new(schema, driver)?)),
        _ => Err(crate::error::SqlcxError::UnknownLanguage(name.to_string())),
    }
}
