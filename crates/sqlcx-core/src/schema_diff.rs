//! Deterministic SQL schema diff and migration-plan generator.
//!
//! Compares two parsed schemas (`tables` and `enums`) and produces a sorted,
//! deterministic [`SchemaDiff`] capturing:
//! - Added, dropped, and altered tables
//! - Added, dropped, and altered columns (type, nullability, default changes)
//! - Primary key and unique constraint changes
//! - Added, dropped, and altered enums (added/removed/reordered values)
//! - Dialect-aware SQL migration plan with destructive-change flags and warnings

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::error::Result;
use crate::ir::{ColumnDef, EnumDef, TableDef};
use crate::parser::resolve_parser;

// -- Public diff types --------------------------------------------------------

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DiffColumn {
    pub name: String,
    pub raw_type: String,
    pub normalized_type: String,
    pub nullable: bool,
    pub has_default: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DiffTable {
    pub name: String,
    pub columns: Vec<DiffColumn>,
    pub primary_key: Vec<String>,
    pub unique_constraints: Vec<Vec<String>>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DiffEnum {
    pub name: String,
    pub values: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct EnumChange {
    pub name: String,
    pub from_values: Vec<String>,
    pub to_values: Vec<String>,
    pub added_values: Vec<String>,
    pub removed_values: Vec<String>,
    pub reordered: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct EnumDiffSet {
    pub added: Vec<DiffEnum>,
    pub dropped: Vec<String>,
    pub altered: Vec<EnumChange>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TypeChange {
    pub from: String,
    pub to: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct NullabilityChange {
    pub from_nullable: bool,
    pub to_nullable: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DefaultChange {
    pub from_has_default: bool,
    pub to_has_default: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ColumnChange {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub type_change: Option<TypeChange>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nullability_change: Option<NullabilityChange>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_change: Option<DefaultChange>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PrimaryKeyChange {
    pub from: Vec<String>,
    pub to: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TableChange {
    pub name: String,
    pub added_columns: Vec<DiffColumn>,
    pub dropped_columns: Vec<String>,
    pub altered_columns: Vec<ColumnChange>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub primary_key_change: Option<PrimaryKeyChange>,
    pub added_unique_constraints: Vec<Vec<String>>,
    pub dropped_unique_constraints: Vec<Vec<String>>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TableDiffSet {
    pub added: Vec<DiffTable>,
    pub dropped: Vec<String>,
    pub altered: Vec<TableChange>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MigrationStatement {
    pub sql: String,
    pub destructive: bool,
    pub description: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MigrationPlan {
    pub dialect: String,
    pub has_destructive_changes: bool,
    pub warnings: Vec<String>,
    pub statements: Vec<MigrationStatement>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SchemaDiffSummary {
    pub added_tables: usize,
    pub dropped_tables: usize,
    pub altered_tables: usize,
    pub added_enums: usize,
    pub dropped_enums: usize,
    pub altered_enums: usize,
    pub statement_count: usize,
    pub has_destructive_changes: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SchemaDiff {
    pub dialect: String,
    pub has_changes: bool,
    pub summary: SchemaDiffSummary,
    pub enums: EnumDiffSet,
    pub tables: TableDiffSet,
    pub migration_plan: MigrationPlan,
}

impl SchemaDiff {
    pub fn is_empty(&self) -> bool {
        !self.has_changes
    }

    /// Format a deterministic, human-readable diff summary and migration plan.
    pub fn format_human(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("Dialect: {}\n", self.dialect));

        if !self.has_changes {
            out.push_str("No schema differences detected.\n");
            return out;
        }

        out.push_str(&format!(
            "Summary: +{} -{} ~{} tables, +{} -{} ~{} enums, {} SQL statement(s){}\n",
            self.summary.added_tables,
            self.summary.dropped_tables,
            self.summary.altered_tables,
            self.summary.added_enums,
            self.summary.dropped_enums,
            self.summary.altered_enums,
            self.summary.statement_count,
            if self.summary.has_destructive_changes {
                " [DESTRUCTIVE]"
            } else {
                ""
            }
        ));

        if !self.enums.added.is_empty()
            || !self.enums.dropped.is_empty()
            || !self.enums.altered.is_empty()
        {
            out.push_str("\nEnums:\n");
            for e in &self.enums.added {
                out.push_str(&format!("  + {} ({})\n", e.name, e.values.join(", ")));
            }
            for name in &self.enums.dropped {
                out.push_str(&format!("  - {}\n", name));
            }
            for ch in &self.enums.altered {
                let mut notes = Vec::new();
                if !ch.added_values.is_empty() {
                    notes.push(format!("added: {}", ch.added_values.join(", ")));
                }
                if !ch.removed_values.is_empty() {
                    notes.push(format!("removed: {}", ch.removed_values.join(", ")));
                }
                if ch.reordered {
                    notes.push("values reordered".to_string());
                }
                out.push_str(&format!("  ~ {} ({})\n", ch.name, notes.join("; ")));
            }
        }

        if !self.tables.added.is_empty()
            || !self.tables.dropped.is_empty()
            || !self.tables.altered.is_empty()
        {
            out.push_str("\nTables:\n");
            for t in &self.tables.added {
                let cols: Vec<String> = t
                    .columns
                    .iter()
                    .map(|c| {
                        let null = if c.nullable { "?" } else { "" };
                        format!("{}:{}{}", c.name, c.normalized_type, null)
                    })
                    .collect();
                out.push_str(&format!("  + {} ({})\n", t.name, cols.join(", ")));
            }
            for name in &self.tables.dropped {
                out.push_str(&format!("  - {}\n", name));
            }
            for ch in &self.tables.altered {
                out.push_str(&format!("  ~ {}\n", ch.name));
                for c in &ch.added_columns {
                    let null = if c.nullable { "NULL" } else { "NOT NULL" };
                    out.push_str(&format!(
                        "      + column {} {} {}\n",
                        c.name, c.raw_type, null
                    ));
                }
                for name in &ch.dropped_columns {
                    out.push_str(&format!("      - column {}\n", name));
                }
                for col_ch in &ch.altered_columns {
                    let mut details = Vec::new();
                    if let Some(tc) = &col_ch.type_change {
                        details.push(format!("type {} -> {}", tc.from, tc.to));
                    }
                    if let Some(nc) = &col_ch.nullability_change {
                        let from_str = if nc.from_nullable { "NULL" } else { "NOT NULL" };
                        let to_str = if nc.to_nullable { "NULL" } else { "NOT NULL" };
                        details.push(format!("nullability {} -> {}", from_str, to_str));
                    }
                    if let Some(dc) = &col_ch.default_change {
                        let from_str = if dc.from_has_default {
                            "DEFAULT"
                        } else {
                            "NO DEFAULT"
                        };
                        let to_str = if dc.to_has_default {
                            "DEFAULT"
                        } else {
                            "NO DEFAULT"
                        };
                        details.push(format!("default {} -> {}", from_str, to_str));
                    }
                    out.push_str(&format!(
                        "      ~ column {} ({})\n",
                        col_ch.name,
                        details.join(", ")
                    ));
                }
                if let Some(pk) = &ch.primary_key_change {
                    out.push_str(&format!(
                        "      ~ primary key ({}) -> ({})\n",
                        pk.from.join(", "),
                        pk.to.join(", ")
                    ));
                }
                for uq in &ch.added_unique_constraints {
                    out.push_str(&format!("      + unique ({})\n", uq.join(", ")));
                }
                for uq in &ch.dropped_unique_constraints {
                    out.push_str(&format!("      - unique ({})\n", uq.join(", ")));
                }
            }
        }

        if !self.migration_plan.warnings.is_empty() {
            out.push_str("\nWarnings:\n");
            for w in &self.migration_plan.warnings {
                out.push_str(&format!("  ! {w}\n"));
            }
        }

        if !self.migration_plan.statements.is_empty() {
            out.push_str("\nMigration Plan:\n");
            for stmt in &self.migration_plan.statements {
                let tag = if stmt.destructive {
                    " [destructive]"
                } else {
                    ""
                };
                out.push_str(&format!("  -- {}{}\n", stmt.description, tag));
                for line in stmt.sql.lines() {
                    out.push_str(&format!("  {line}\n"));
                }
            }
        }

        out
    }

    /// Render the migration plan as standalone executable SQL (with warning comments).
    pub fn format_migration_sql(&self) -> String {
        if !self.has_changes {
            return "-- No schema differences detected.\n".to_string();
        }
        let mut out = String::new();
        out.push_str(&format!(
            "-- Migration plan generated by sqlcx diff (dialect: {})\n",
            self.dialect
        ));
        for w in &self.migration_plan.warnings {
            out.push_str(&format!("-- WARNING: {w}\n"));
        }
        for stmt in &self.migration_plan.statements {
            out.push('\n');
            out.push_str(&format!("-- {}\n", stmt.description));
            out.push_str(&stmt.sql);
            out.push('\n');
        }
        out
    }
}

// -- Diff engine --------------------------------------------------------------

fn to_diff_column(col: &ColumnDef) -> DiffColumn {
    DiffColumn {
        name: col.name.clone(),
        raw_type: col.sql_type.raw.clone(),
        normalized_type: canonical_type_signature(col),
        nullable: col.nullable,
        has_default: col.has_default,
    }
}

fn to_diff_table(table: &TableDef) -> DiffTable {
    DiffTable {
        name: table.name.clone(),
        columns: table.columns.iter().map(to_diff_column).collect(),
        primary_key: table.primary_key.clone(),
        unique_constraints: canonicalize_unique_constraints(&table.unique_constraints),
    }
}

fn to_diff_enum(enum_def: &EnumDef) -> DiffEnum {
    DiffEnum {
        name: enum_def.name.clone(),
        values: enum_def.values.clone(),
    }
}

fn canonical_type_signature(col: &ColumnDef) -> String {
    if let Some(values) = &col.sql_type.enum_values {
        let quoted: Vec<String> = values
            .iter()
            .map(|v| format!("'{}'", v.replace('\'', "''")))
            .collect();
        return format!("enum({})", quoted.join(", "));
    }
    col.sql_type.normalized.to_lowercase()
}

fn canonicalize_unique_constraints(constraints: &[Vec<String>]) -> Vec<Vec<String>> {
    let mut unique_set: BTreeSet<Vec<String>> = BTreeSet::new();
    for cols in constraints {
        let lowered: Vec<String> = cols.iter().map(|c| c.to_lowercase()).collect();
        if !lowered.is_empty() {
            unique_set.insert(lowered);
        }
    }
    unique_set.into_iter().collect()
}

fn diff_enums(from_enums: &[EnumDef], to_enums: &[EnumDef]) -> EnumDiffSet {
    let from_map: BTreeMap<String, &EnumDef> = from_enums
        .iter()
        .map(|e| (e.name.to_lowercase(), e))
        .collect();
    let to_map: BTreeMap<String, &EnumDef> = to_enums
        .iter()
        .map(|e| (e.name.to_lowercase(), e))
        .collect();

    let mut added = Vec::new();
    let mut dropped = Vec::new();
    let mut altered = Vec::new();

    for (key, to_e) in &to_map {
        match from_map.get(key) {
            None => added.push(to_diff_enum(to_e)),
            Some(from_e) => {
                if from_e.values != to_e.values {
                    let from_set: BTreeSet<&str> =
                        from_e.values.iter().map(String::as_str).collect();
                    let to_set: BTreeSet<&str> = to_e.values.iter().map(String::as_str).collect();

                    let added_values: Vec<String> = to_e
                        .values
                        .iter()
                        .filter(|v| !from_set.contains(v.as_str()))
                        .cloned()
                        .collect();
                    let removed_values: Vec<String> = from_e
                        .values
                        .iter()
                        .filter(|v| !to_set.contains(v.as_str()))
                        .cloned()
                        .collect();
                    let reordered = added_values.is_empty() && removed_values.is_empty();

                    altered.push(EnumChange {
                        name: to_e.name.clone(),
                        from_values: from_e.values.clone(),
                        to_values: to_e.values.clone(),
                        added_values,
                        removed_values,
                        reordered,
                    });
                }
            }
        }
    }

    for (key, from_e) in &from_map {
        if !to_map.contains_key(key) {
            dropped.push(from_e.name.clone());
        }
    }

    EnumDiffSet {
        added,
        dropped,
        altered,
    }
}

fn diff_table_pair(from_table: &TableDef, to_table: &TableDef) -> Option<TableChange> {
    let from_cols: BTreeMap<String, &ColumnDef> = from_table
        .columns
        .iter()
        .map(|c| (c.name.to_lowercase(), c))
        .collect();
    let to_cols: BTreeMap<String, &ColumnDef> = to_table
        .columns
        .iter()
        .map(|c| (c.name.to_lowercase(), c))
        .collect();

    let mut added_columns = Vec::new();
    let mut dropped_columns = Vec::new();
    let mut altered_columns = Vec::new();

    for (key, to_c) in &to_cols {
        match from_cols.get(key) {
            None => added_columns.push(to_diff_column(to_c)),
            Some(from_c) => {
                let from_sig = canonical_type_signature(from_c);
                let to_sig = canonical_type_signature(to_c);
                let type_change = if from_sig != to_sig {
                    Some(TypeChange {
                        from: from_sig,
                        to: to_sig,
                    })
                } else {
                    None
                };
                let nullability_change = if from_c.nullable != to_c.nullable {
                    Some(NullabilityChange {
                        from_nullable: from_c.nullable,
                        to_nullable: to_c.nullable,
                    })
                } else {
                    None
                };
                let default_change = if from_c.has_default != to_c.has_default {
                    Some(DefaultChange {
                        from_has_default: from_c.has_default,
                        to_has_default: to_c.has_default,
                    })
                } else {
                    None
                };

                if type_change.is_some() || nullability_change.is_some() || default_change.is_some()
                {
                    altered_columns.push(ColumnChange {
                        name: to_c.name.clone(),
                        type_change,
                        nullability_change,
                        default_change,
                    });
                }
            }
        }
    }

    for (key, from_c) in &from_cols {
        if !to_cols.contains_key(key) {
            dropped_columns.push(from_c.name.clone());
        }
    }

    let from_pk: Vec<String> = from_table
        .primary_key
        .iter()
        .map(|c| c.to_lowercase())
        .collect();
    let to_pk: Vec<String> = to_table
        .primary_key
        .iter()
        .map(|c| c.to_lowercase())
        .collect();
    let primary_key_change = if from_pk != to_pk {
        Some(PrimaryKeyChange {
            from: from_pk,
            to: to_pk,
        })
    } else {
        None
    };

    let from_uniques: BTreeSet<Vec<String>> =
        canonicalize_unique_constraints(&from_table.unique_constraints)
            .into_iter()
            .collect();
    let to_uniques: BTreeSet<Vec<String>> =
        canonicalize_unique_constraints(&to_table.unique_constraints)
            .into_iter()
            .collect();

    let added_unique_constraints: Vec<Vec<String>> =
        to_uniques.difference(&from_uniques).cloned().collect();
    let dropped_unique_constraints: Vec<Vec<String>> =
        from_uniques.difference(&to_uniques).cloned().collect();

    let has_any = !added_columns.is_empty()
        || !dropped_columns.is_empty()
        || !altered_columns.is_empty()
        || primary_key_change.is_some()
        || !added_unique_constraints.is_empty()
        || !dropped_unique_constraints.is_empty();

    has_any.then(|| TableChange {
        name: to_table.name.clone(),
        added_columns,
        dropped_columns,
        altered_columns,
        primary_key_change,
        added_unique_constraints,
        dropped_unique_constraints,
    })
}

fn diff_tables(from_tables: &[TableDef], to_tables: &[TableDef]) -> TableDiffSet {
    let from_map: BTreeMap<String, &TableDef> = from_tables
        .iter()
        .map(|t| (t.name.to_lowercase(), t))
        .collect();
    let to_map: BTreeMap<String, &TableDef> = to_tables
        .iter()
        .map(|t| (t.name.to_lowercase(), t))
        .collect();

    let mut added = Vec::new();
    let mut dropped = Vec::new();
    let mut altered = Vec::new();

    for (key, to_t) in &to_map {
        match from_map.get(key) {
            None => added.push(to_diff_table(to_t)),
            Some(from_t) => {
                if let Some(change) = diff_table_pair(from_t, to_t) {
                    altered.push(change);
                }
            }
        }
    }

    for (key, from_t) in &from_map {
        if !to_map.contains_key(key) {
            dropped.push(from_t.name.clone());
        }
    }

    TableDiffSet {
        added,
        dropped,
        altered,
    }
}

// -- Migration plan SQL generation --------------------------------------------

const SQL_RESERVED_IDENT_WORDS: &[&str] = &[
    "all",
    "alter",
    "and",
    "as",
    "by",
    "case",
    "check",
    "column",
    "constraint",
    "create",
    "default",
    "delete",
    "desc",
    "distinct",
    "drop",
    "else",
    "end",
    "exists",
    "false",
    "foreign",
    "from",
    "full",
    "grant",
    "group",
    "having",
    "in",
    "index",
    "inner",
    "insert",
    "into",
    "is",
    "join",
    "key",
    "left",
    "like",
    "limit",
    "not",
    "null",
    "offset",
    "on",
    "or",
    "order",
    "outer",
    "primary",
    "references",
    "returning",
    "right",
    "select",
    "set",
    "table",
    "then",
    "to",
    "true",
    "union",
    "unique",
    "update",
    "user",
    "using",
    "values",
    "when",
    "where",
    "with",
];

fn quote_sql_ident(dialect: &str, ident: &str) -> String {
    let is_simple = !ident.is_empty()
        && ident
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && ident
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && !SQL_RESERVED_IDENT_WORDS.contains(&ident.to_lowercase().as_str());

    if is_simple {
        return ident.to_string();
    }

    match dialect {
        "mysql" => format!("`{}`", ident.replace('`', "``")),
        _ => format!("\"{}\"", ident.replace('"', "\"\"")),
    }
}

fn quote_sql_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

fn render_create_table_sql(dialect: &str, table: &DiffTable) -> String {
    let mut lines: Vec<String> = Vec::new();
    let single_pk = table.primary_key.len() == 1;

    for col in &table.columns {
        let mut parts = vec![quote_sql_ident(dialect, &col.name), col.raw_type.clone()];
        if single_pk && table.primary_key[0].eq_ignore_ascii_case(&col.name) {
            parts.push("PRIMARY KEY".to_string());
        } else if !col.nullable {
            parts.push("NOT NULL".to_string());
        }
        lines.push(format!("  {}", parts.join(" ")));
    }

    if table.primary_key.len() > 1 {
        let pk_cols: Vec<String> = table
            .primary_key
            .iter()
            .map(|c| quote_sql_ident(dialect, c))
            .collect();
        lines.push(format!("  PRIMARY KEY ({})", pk_cols.join(", ")));
    }

    for uq in &table.unique_constraints {
        let uq_cols: Vec<String> = uq.iter().map(|c| quote_sql_ident(dialect, c)).collect();
        lines.push(format!("  UNIQUE ({})", uq_cols.join(", ")));
    }

    format!(
        "CREATE TABLE {} (\n{}\n);",
        quote_sql_ident(dialect, &table.name),
        lines.join(",\n")
    )
}

fn build_migration_plan(
    dialect: &str,
    enums: &EnumDiffSet,
    tables: &TableDiffSet,
    to_tables: &[TableDef],
) -> MigrationPlan {
    let mut statements = Vec::new();
    let mut warnings = Vec::new();
    let to_table_map: BTreeMap<String, &TableDef> = to_tables
        .iter()
        .map(|t| (t.name.to_lowercase(), t))
        .collect();

    // 1. Added enums (Postgres)
    for e in &enums.added {
        if dialect == "postgres" {
            let vals: Vec<String> = e.values.iter().map(|v| quote_sql_literal(v)).collect();
            statements.push(MigrationStatement {
                sql: format!(
                    "CREATE TYPE {} AS ENUM ({});",
                    quote_sql_ident(dialect, &e.name),
                    vals.join(", ")
                ),
                destructive: false,
                description: format!("Create enum {}", e.name),
            });
        }
    }

    // 2. Altered enums
    for ch in &enums.altered {
        if dialect == "postgres" {
            for val in &ch.added_values {
                statements.push(MigrationStatement {
                    sql: format!(
                        "ALTER TYPE {} ADD VALUE {};",
                        quote_sql_ident(dialect, &ch.name),
                        quote_sql_literal(val)
                    ),
                    destructive: false,
                    description: format!("Add value '{}' to enum {}", val, ch.name),
                });
            }
            if !ch.removed_values.is_empty() {
                warnings.push(format!(
                    "enum `{}` removed value(s) [{}]: PostgreSQL requires recreating the enum type manually",
                    ch.name,
                    ch.removed_values.join(", ")
                ));
            }
            if ch.reordered {
                warnings.push(format!(
                    "enum `{}` changed value ordering: PostgreSQL requires recreating the enum type manually",
                    ch.name
                ));
            }
        }
    }

    // 3. Added tables
    for t in &tables.added {
        statements.push(MigrationStatement {
            sql: render_create_table_sql(dialect, t),
            destructive: false,
            description: format!("Create table {}", t.name),
        });
    }

    // 4. Altered tables
    for ch in &tables.altered {
        let tbl_ident = quote_sql_ident(dialect, &ch.name);
        let to_table = to_table_map.get(&ch.name.to_lowercase()).copied();

        for col in &ch.added_columns {
            let col_ident = quote_sql_ident(dialect, &col.name);
            let null_clause = if col.nullable { "" } else { " NOT NULL" };
            if !col.nullable && !col.has_default {
                warnings.push(format!(
                    "adding NOT NULL column `{}.{}` without a DEFAULT may fail on non-empty tables",
                    ch.name, col.name
                ));
            }
            statements.push(MigrationStatement {
                sql: format!(
                    "ALTER TABLE {} ADD COLUMN {} {}{};",
                    tbl_ident, col_ident, col.raw_type, null_clause
                ),
                destructive: false,
                description: format!("Add column {}.{}", ch.name, col.name),
            });
        }

        for col_ch in &ch.altered_columns {
            let col_ident = quote_sql_ident(dialect, &col_ch.name);
            let to_col = to_table.and_then(|t| {
                t.columns
                    .iter()
                    .find(|c| c.name.eq_ignore_ascii_case(&col_ch.name))
            });
            let to_raw_type = to_col
                .map(|c| c.sql_type.raw.as_str())
                .or_else(|| col_ch.type_change.as_ref().map(|tc| tc.to.as_str()))
                .unwrap_or("TEXT");
            let to_nullable = to_col.map(|c| c.nullable).unwrap_or(true);

            match dialect {
                "postgres" => {
                    if let Some(tc) = &col_ch.type_change {
                        statements.push(MigrationStatement {
                            sql: format!(
                                "ALTER TABLE {} ALTER COLUMN {} TYPE {};",
                                tbl_ident, col_ident, to_raw_type
                            ),
                            destructive: false,
                            description: format!(
                                "Change type of {}.{} ({} -> {})",
                                ch.name, col_ch.name, tc.from, tc.to
                            ),
                        });
                    }
                    if let Some(nc) = &col_ch.nullability_change {
                        if nc.to_nullable {
                            statements.push(MigrationStatement {
                                sql: format!(
                                    "ALTER TABLE {} ALTER COLUMN {} DROP NOT NULL;",
                                    tbl_ident, col_ident
                                ),
                                destructive: false,
                                description: format!(
                                    "Make column {}.{} nullable",
                                    ch.name, col_ch.name
                                ),
                            });
                        } else {
                            warnings.push(format!(
                                "setting `{}.{}` to NOT NULL may fail if existing rows contain NULL values",
                                ch.name, col_ch.name
                            ));
                            statements.push(MigrationStatement {
                                sql: format!(
                                    "ALTER TABLE {} ALTER COLUMN {} SET NOT NULL;",
                                    tbl_ident, col_ident
                                ),
                                destructive: false,
                                description: format!(
                                    "Make column {}.{} NOT NULL",
                                    ch.name, col_ch.name
                                ),
                            });
                        }
                    }
                }
                "mysql" => {
                    if col_ch.type_change.is_some() || col_ch.nullability_change.is_some() {
                        if col_ch
                            .nullability_change
                            .as_ref()
                            .is_some_and(|nc| !nc.to_nullable)
                        {
                            warnings.push(format!(
                                "setting `{}.{}` to NOT NULL may fail if existing rows contain NULL values",
                                ch.name, col_ch.name
                            ));
                        }
                        let null_kw = if to_nullable { "NULL" } else { "NOT NULL" };
                        statements.push(MigrationStatement {
                            sql: format!(
                                "ALTER TABLE {} MODIFY COLUMN {} {} {};",
                                tbl_ident, col_ident, to_raw_type, null_kw
                            ),
                            destructive: false,
                            description: format!("Modify column {}.{}", ch.name, col_ch.name),
                        });
                    }
                }
                _ => {
                    // SQLite does not support ALTER COLUMN TYPE / SET NOT NULL in place.
                    if col_ch.type_change.is_some() || col_ch.nullability_change.is_some() {
                        warnings.push(format!(
                            "SQLite requires a table rebuild to alter column `{}.{}` type or nullability",
                            ch.name, col_ch.name
                        ));
                    }
                }
            }
        }

        for uq in &ch.added_unique_constraints {
            let cols: Vec<String> = uq.iter().map(|c| quote_sql_ident(dialect, c)).collect();
            if dialect == "sqlite" {
                let idx_name = format!("idx_{}_{}_unique", ch.name, uq.join("_"));
                statements.push(MigrationStatement {
                    sql: format!(
                        "CREATE UNIQUE INDEX {} ON {} ({});",
                        quote_sql_ident(dialect, &idx_name),
                        tbl_ident,
                        cols.join(", ")
                    ),
                    destructive: false,
                    description: format!("Add unique index on {} ({})", ch.name, uq.join(", ")),
                });
            } else {
                statements.push(MigrationStatement {
                    sql: format!(
                        "ALTER TABLE {} ADD UNIQUE ({});",
                        tbl_ident,
                        cols.join(", ")
                    ),
                    destructive: false,
                    description: format!(
                        "Add unique constraint on {} ({})",
                        ch.name,
                        uq.join(", ")
                    ),
                });
            }
        }

        if let Some(pk) = &ch.primary_key_change {
            warnings.push(format!(
                "primary key changed on `{}` (({}) -> ({})): verify constraint migration manually",
                ch.name,
                pk.from.join(", "),
                pk.to.join(", ")
            ));
        }

        for col_name in &ch.dropped_columns {
            warnings.push(format!(
                "dropping column `{}.{}` is destructive and will discard column data",
                ch.name, col_name
            ));
            statements.push(MigrationStatement {
                sql: format!(
                    "ALTER TABLE {} DROP COLUMN {};",
                    tbl_ident,
                    quote_sql_ident(dialect, col_name)
                ),
                destructive: true,
                description: format!("Drop column {}.{}", ch.name, col_name),
            });
        }
    }

    // 5. Dropped tables
    for tbl_name in &tables.dropped {
        warnings.push(format!(
            "dropping table `{}` is destructive and will delete all table data",
            tbl_name
        ));
        statements.push(MigrationStatement {
            sql: format!("DROP TABLE {};", quote_sql_ident(dialect, tbl_name)),
            destructive: true,
            description: format!("Drop table {}", tbl_name),
        });
    }

    // 6. Dropped enums (Postgres)
    for enum_name in &enums.dropped {
        if dialect == "postgres" {
            warnings.push(format!(
                "dropping enum `{}` is destructive if columns still reference it",
                enum_name
            ));
            statements.push(MigrationStatement {
                sql: format!("DROP TYPE {};", quote_sql_ident(dialect, enum_name)),
                destructive: true,
                description: format!("Drop enum {}", enum_name),
            });
        }
    }

    let has_destructive_changes = statements.iter().any(|s| s.destructive)
        || enums.altered.iter().any(|e| !e.removed_values.is_empty());

    MigrationPlan {
        dialect: dialect.to_string(),
        has_destructive_changes,
        warnings,
        statements,
    }
}

/// Compare two parsed schemas (tables + enums) and build a deterministic diff
/// and dialect-aware SQL migration plan.
pub fn diff_schemas(
    dialect: &str,
    from_tables: &[TableDef],
    from_enums: &[EnumDef],
    to_tables: &[TableDef],
    to_enums: &[EnumDef],
) -> SchemaDiff {
    let dialect_norm = dialect.to_lowercase();
    let enums = diff_enums(from_enums, to_enums);
    let tables = diff_tables(from_tables, to_tables);
    let migration_plan = build_migration_plan(&dialect_norm, &enums, &tables, to_tables);

    let has_changes = !enums.added.is_empty()
        || !enums.dropped.is_empty()
        || !enums.altered.is_empty()
        || !tables.added.is_empty()
        || !tables.dropped.is_empty()
        || !tables.altered.is_empty();

    let summary = SchemaDiffSummary {
        added_tables: tables.added.len(),
        dropped_tables: tables.dropped.len(),
        altered_tables: tables.altered.len(),
        added_enums: enums.added.len(),
        dropped_enums: enums.dropped.len(),
        altered_enums: enums.altered.len(),
        statement_count: migration_plan.statements.len(),
        has_destructive_changes: migration_plan.has_destructive_changes,
    };

    SchemaDiff {
        dialect: dialect_norm,
        has_changes,
        summary,
        enums,
        tables,
        migration_plan,
    }
}

/// Parse two raw SQL schema strings with the named dialect parser (`postgres`,
/// `mysql`, `sqlite`) and return their deterministic [`SchemaDiff`].
pub fn diff_schema_sql(parser_name: &str, from_sql: &str, to_sql: &str) -> Result<SchemaDiff> {
    let parser = resolve_parser(parser_name)?;
    let (from_tables, from_enums) = parser.parse_schema(from_sql)?;
    let (to_tables, to_enums) = parser.parse_schema(to_sql)?;
    Ok(diff_schemas(
        parser_name,
        &from_tables,
        &from_enums,
        &to_tables,
        &to_enums,
    ))
}

// -- Tests --------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_schemas_produce_empty_diff() {
        let sql = r#"
CREATE TYPE role AS ENUM ('admin', 'member');
CREATE TABLE users (
  id SERIAL PRIMARY KEY,
  email TEXT NOT NULL UNIQUE,
  role role NOT NULL DEFAULT 'member'
);
"#;
        let diff = diff_schema_sql("postgres", sql, sql).unwrap();
        assert!(diff.is_empty());
        assert!(!diff.has_changes);
        assert_eq!(diff.summary.statement_count, 0);
        assert!(!diff.migration_plan.has_destructive_changes);
        assert!(diff.format_human().contains("No schema differences"));
    }

    #[test]
    fn detects_added_dropped_tables_columns_nullability_and_enums_postgres() {
        let from_sql = r#"
CREATE TYPE user_status AS ENUM ('active', 'inactive');
CREATE TYPE legacy_kind AS ENUM ('a', 'b');

CREATE TABLE users (
  id SERIAL PRIMARY KEY,
  email TEXT NOT NULL,
  bio TEXT,
  old_code INTEGER
);

CREATE TABLE legacy_logs (
  id SERIAL PRIMARY KEY,
  message TEXT NOT NULL
);
"#;

        let to_sql = r#"
CREATE TYPE user_status AS ENUM ('active', 'inactive', 'suspended');
CREATE TYPE billing_tier AS ENUM ('free', 'pro');

CREATE TABLE users (
  id SERIAL PRIMARY KEY,
  email TEXT,
  bio TEXT NOT NULL,
  score BIGINT NOT NULL,
  tier billing_tier NOT NULL DEFAULT 'free'
);

CREATE TABLE projects (
  id SERIAL PRIMARY KEY,
  owner_id INTEGER NOT NULL,
  slug TEXT NOT NULL UNIQUE
);
"#;

        let diff = diff_schema_sql("postgres", from_sql, to_sql).unwrap();
        assert!(diff.has_changes);
        assert_eq!(diff.summary.added_tables, 1);
        assert_eq!(diff.summary.dropped_tables, 1);
        assert_eq!(diff.summary.altered_tables, 1);
        assert_eq!(diff.summary.added_enums, 1);
        assert_eq!(diff.summary.dropped_enums, 1);
        assert_eq!(diff.summary.altered_enums, 1);
        assert!(diff.summary.has_destructive_changes);

        assert_eq!(diff.enums.added[0].name, "billing_tier");
        assert_eq!(diff.enums.dropped, vec!["legacy_kind"]);
        assert_eq!(diff.enums.altered[0].name, "user_status");
        assert_eq!(diff.enums.altered[0].added_values, vec!["suspended"]);
        assert!(diff.enums.altered[0].removed_values.is_empty());

        assert_eq!(diff.tables.added[0].name, "projects");
        assert_eq!(diff.tables.dropped, vec!["legacy_logs"]);

        let users_ch = &diff.tables.altered[0];
        assert_eq!(users_ch.name, "users");
        assert_eq!(
            users_ch
                .added_columns
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>(),
            vec!["score", "tier"]
        );
        assert_eq!(users_ch.dropped_columns, vec!["old_code"]);

        let bio_ch = users_ch
            .altered_columns
            .iter()
            .find(|c| c.name == "bio")
            .unwrap();
        assert_eq!(
            bio_ch.nullability_change,
            Some(NullabilityChange {
                from_nullable: true,
                to_nullable: false
            })
        );

        let email_ch = users_ch
            .altered_columns
            .iter()
            .find(|c| c.name == "email")
            .unwrap();
        assert_eq!(
            email_ch.nullability_change,
            Some(NullabilityChange {
                from_nullable: false,
                to_nullable: true
            })
        );

        let sql = diff.format_migration_sql();
        assert!(sql.contains("CREATE TYPE billing_tier AS ENUM ('free', 'pro');"));
        assert!(sql.contains("ALTER TYPE user_status ADD VALUE 'suspended';"));
        assert!(sql.contains("CREATE TABLE projects"));
        assert!(sql.contains("ALTER TABLE users ADD COLUMN score BIGINT NOT NULL;"));
        assert!(sql.contains("ALTER TABLE users ALTER COLUMN bio SET NOT NULL;"));
        assert!(sql.contains("ALTER TABLE users ALTER COLUMN email DROP NOT NULL;"));
        assert!(sql.contains("ALTER TABLE users DROP COLUMN old_code;"));
        assert!(sql.contains("DROP TABLE legacy_logs;"));
        assert!(sql.contains("DROP TYPE legacy_kind;"));
    }

    #[test]
    fn diff_is_deterministic_regardless_of_input_declaration_order() {
        let from_a = r#"
CREATE TABLE zeta (id SERIAL PRIMARY KEY, b TEXT, a INTEGER NOT NULL);
CREATE TABLE alpha (id SERIAL PRIMARY KEY, x TEXT NOT NULL);
"#;
        let from_b = r#"
CREATE TABLE alpha (x TEXT NOT NULL, id SERIAL PRIMARY KEY);
CREATE TABLE zeta (a INTEGER NOT NULL, id SERIAL PRIMARY KEY, b TEXT);
"#;
        let to_sql = r#"
CREATE TABLE alpha (id SERIAL PRIMARY KEY, x TEXT, y BOOLEAN NOT NULL);
CREATE TABLE beta (id SERIAL PRIMARY KEY, name TEXT NOT NULL);
"#;

        let diff_a = diff_schema_sql("postgres", from_a, to_sql).unwrap();
        let diff_b = diff_schema_sql("postgres", from_b, to_sql).unwrap();
        assert_eq!(diff_a, diff_b);
        assert_eq!(
            serde_json::to_string(&diff_a).unwrap(),
            serde_json::to_string(&diff_b).unwrap()
        );
    }

    #[test]
    fn detects_enum_value_removal_and_reordering_warnings() {
        let from_sql = r#"
CREATE TYPE status AS ENUM ('draft', 'review', 'published');
CREATE TYPE priority AS ENUM ('low', 'medium', 'high');
"#;
        let to_sql = r#"
CREATE TYPE status AS ENUM ('draft', 'published');
CREATE TYPE priority AS ENUM ('high', 'medium', 'low');
"#;

        let diff = diff_schema_sql("postgres", from_sql, to_sql).unwrap();
        assert_eq!(diff.enums.altered.len(), 2);
        let priority = diff
            .enums
            .altered
            .iter()
            .find(|e| e.name == "priority")
            .unwrap();
        assert!(priority.reordered);
        assert!(priority.added_values.is_empty());
        assert!(priority.removed_values.is_empty());

        let status = diff
            .enums
            .altered
            .iter()
            .find(|e| e.name == "status")
            .unwrap();
        assert_eq!(status.removed_values, vec!["review"]);
        assert!(diff.migration_plan.has_destructive_changes);
        assert!(
            diff.migration_plan
                .warnings
                .iter()
                .any(|w| w.contains("removed value(s) [review]"))
        );
        assert!(
            diff.migration_plan
                .warnings
                .iter()
                .any(|w| w.contains("changed value ordering"))
        );
    }

    #[test]
    fn mysql_and_sqlite_emit_dialect_appropriate_migration_plans() {
        let mysql_from = r#"
CREATE TABLE items (
  id INT AUTO_INCREMENT PRIMARY KEY,
  status ENUM('open', 'closed') NOT NULL,
  note VARCHAR(255)
);
"#;
        let mysql_to = r#"
CREATE TABLE items (
  id INT AUTO_INCREMENT PRIMARY KEY,
  status ENUM('open', 'pending', 'closed') NOT NULL,
  note TEXT NOT NULL
);
"#;
        let mysql_diff = diff_schema_sql("mysql", mysql_from, mysql_to).unwrap();
        let mysql_sql = mysql_diff.format_migration_sql();
        assert!(mysql_sql.contains("ALTER TABLE items MODIFY COLUMN note TEXT NOT NULL;"));
        assert!(mysql_sql.contains(
            "ALTER TABLE items MODIFY COLUMN status ENUM('open', 'pending', 'closed') NOT NULL;"
        ));

        let sqlite_from = r#"
CREATE TABLE tasks (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  title TEXT NOT NULL,
  body TEXT
);
"#;
        let sqlite_to = r#"
CREATE TABLE tasks (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  title TEXT NOT NULL,
  body TEXT NOT NULL,
  done INTEGER NOT NULL DEFAULT 0
);
"#;
        let sqlite_diff = diff_schema_sql("sqlite", sqlite_from, sqlite_to).unwrap();
        let sqlite_sql = sqlite_diff.format_migration_sql();
        assert!(sqlite_sql.contains("ALTER TABLE tasks ADD COLUMN done INTEGER NOT NULL;"));
        assert!(
            sqlite_diff
                .migration_plan
                .warnings
                .iter()
                .any(|w| w.contains("SQLite requires a table rebuild"))
        );
    }

    #[test]
    fn quotes_reserved_table_and_column_identifiers_in_migration_sql() {
        let from_sql = "";
        let to_sql = r#"
CREATE TABLE "order" (
  id SERIAL PRIMARY KEY,
  "select" TEXT NOT NULL
);
"#;
        let diff = diff_schema_sql("postgres", from_sql, to_sql).unwrap();
        let sql = diff.format_migration_sql();
        assert!(sql.contains("CREATE TABLE \"order\""));
        assert!(sql.contains("\"select\" TEXT NOT NULL"));
    }
}
