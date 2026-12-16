//! SQL VIEW and MATERIALIZED VIEW column inference.
//!
//! Resolves `CREATE [OR REPLACE] [MATERIALIZED] VIEW` definitions into [`TableDef`]
//! entries (marked with [`RelationKind::View`] or [`RelationKind::MaterializedView`])
//! by reusing the CTE, JOIN, compound SELECT, and expression type resolvers.

use std::collections::HashSet;

use crate::error::Result;
use crate::ir::{ColumnDef, EnumDef, RelationKind, TableDef};
use crate::parser::compound::resolve_compound_select_columns;
use crate::parser::cte::resolve_cte_context_for_dialect;
use crate::parser::ddl::{CreateViewBlock, extract_create_view_blocks};
use crate::parser::expr::SqlDialect;
use crate::parser::{find_from_table_in_sql, mask_sql_string_literals, strip_ident_quotes};

use regex::Regex;
use std::sync::LazyLock;

static VIEW_REF_TABLE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)\b(?:FROM|JOIN)\s+(?:(?:[`"\[]?[A-Za-z_][A-Za-z0-9_]*[`"\]]?)\.)?([`"\[]?[A-Za-z_][A-Za-z0-9_]*[`"\]]?)"#,
    )
    .unwrap()
});

/// Extract referenced relation names from `FROM` and `JOIN` clauses inside a view query
/// (used to resolve chained views in dependency order).
pub(crate) fn extract_view_referenced_relations(query_sql: &str) -> Vec<String> {
    let masked = mask_sql_string_literals(query_sql);
    let mut refs = Vec::new();
    let mut seen = HashSet::new();
    for cap in VIEW_REF_TABLE_RE.captures_iter(&masked) {
        let name = strip_ident_quotes(&cap[1]).to_lowercase();
        if !name.is_empty() && name != "select" && seen.insert(name.clone()) {
            refs.push(name);
        }
    }
    refs
}

fn resolve_single_view(
    block: &CreateViewBlock,
    existing_tables: &[TableDef],
    enums: &[EnumDef],
    dialect: SqlDialect,
) -> Result<TableDef> {
    let supports_recursive = !matches!(dialect, SqlDialect::MySql);
    let cte_res = resolve_cte_context_for_dialect(
        &block.query_sql,
        existing_tables,
        enums,
        dialect,
        "<schema>",
        supports_recursive,
    )?;

    let (effective_tables, main_start): (&[TableDef], usize) = match &cte_res {
        Some(res) => (&res.effective_tables, res.main_start),
        None => (existing_tables, 0),
    };
    let main_sql = &block.query_sql[main_start..];
    let primary_table = find_from_table_in_sql(main_sql, effective_tables);

    let raw_cols = resolve_compound_select_columns(
        main_sql,
        primary_table,
        effective_tables,
        enums,
        dialect,
        "<schema>",
    )?;

    let columns: Vec<ColumnDef> = raw_cols
        .into_iter()
        .enumerate()
        .map(|(idx, mut col)| {
            if let Some(explicit) = block.explicit_columns.get(idx) {
                col.name = explicit.clone();
                col.alias = None;
            } else if let Some(alias) = col.alias.take() {
                col.name = alias;
            }
            col.source_table = None;
            col.has_default = false;
            col
        })
        .collect();

    Ok(TableDef {
        name: block.name.clone(),
        columns,
        primary_key: Vec::new(),
        unique_constraints: Vec::new(),
        kind: if block.is_materialized {
            RelationKind::MaterializedView
        } else {
            RelationKind::View
        },
    })
}

/// Parse all `CREATE [MATERIALIZED] VIEW` statements in `sql` and append (or replace)
/// their resolved [`TableDef`]s in `tables`.
pub(crate) fn resolve_views_into_tables(
    sql: &str,
    tables: &mut Vec<TableDef>,
    enums: &[EnumDef],
    dialect: SqlDialect,
) -> Result<()> {
    let views = extract_create_view_blocks(sql);
    if views.is_empty() {
        return Ok(());
    }

    let pending_view_names: HashSet<String> = views.iter().map(|v| v.name.clone()).collect();
    let mut remaining: Vec<CreateViewBlock> = views;

    // Resolve views in dependency order when one view selects from another view.
    let max_passes = remaining.len();
    for _ in 0..max_passes {
        if remaining.is_empty() {
            break;
        }
        let known_names: HashSet<String> = tables.iter().map(|t| t.name.clone()).collect();
        let mut next_remaining = Vec::new();
        let mut progressed = false;

        for block in remaining {
            let refs = extract_view_referenced_relations(&block.query_sql);
            let waits_on_other_view = refs.iter().any(|r| {
                r != &block.name && pending_view_names.contains(r) && !known_names.contains(r)
            });

            if waits_on_other_view {
                next_remaining.push(block);
                continue;
            }

            let view_def = resolve_single_view(&block, tables, enums, dialect)?;
            upsert_view_def(tables, view_def);
            progressed = true;
        }

        remaining = next_remaining;
        if !progressed {
            break;
        }
    }

    // Resolve any remaining views (e.g. cyclic or referencing external relations) cleanly.
    for block in remaining {
        let view_def = resolve_single_view(&block, tables, enums, dialect)?;
        upsert_view_def(tables, view_def);
    }

    Ok(())
}

fn upsert_view_def(tables: &mut Vec<TableDef>, view_def: TableDef) {
    if let Some(existing) = tables
        .iter_mut()
        .find(|t| t.name == view_def.name && t.kind.is_view())
    {
        *existing = view_def;
    } else {
        tables.push(view_def);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::SqlTypeCategory;
    use crate::parser::DatabaseParser;
    use crate::parser::mysql::MySqlParser;
    use crate::parser::postgres::PostgresParser;
    use crate::parser::sqlite::SqliteParser;

    #[test]
    fn parses_postgres_views_materialized_views_and_chained_views() {
        let schema = r#"
CREATE TYPE account_tier AS ENUM ('free', 'pro', 'enterprise');

CREATE TABLE orgs (
  id SERIAL PRIMARY KEY,
  slug TEXT NOT NULL,
  tier account_tier NOT NULL
);

CREATE TABLE users (
  id SERIAL PRIMARY KEY,
  org_id INTEGER NOT NULL,
  email TEXT NOT NULL,
  bio TEXT
);

CREATE VIEW active_user_summary AS
SELECT
  u.id,
  u.email,
  u.org_id,
  o.slug AS org_slug,
  o.tier AS org_tier,
  COALESCE(u.bio, '') AS bio_text
FROM users u
LEFT JOIN orgs o ON o.id = u.org_id;

CREATE VIEW org_directory (org_id, org_slug, member_count) AS
SELECT
  a.org_id,
  a.org_slug,
  COUNT(a.id)
FROM active_user_summary a
GROUP BY a.org_id, a.org_slug;

CREATE MATERIALIZED VIEW IF NOT EXISTS org_stats WITH (fillfactor = 80) AS
WITH counts AS (
  SELECT org_id, COUNT(*) AS total_users
  FROM users
  GROUP BY org_id
)
SELECT o.id, o.slug, COALESCE(c.total_users, 0) AS total_users
FROM orgs o
LEFT JOIN counts c ON c.org_id = o.id
WITH NO DATA;
"#;
        let parser = PostgresParser::new();
        let (tables, enums) = parser.parse_schema(schema).unwrap();

        let summary = tables
            .iter()
            .find(|t| t.name == "active_user_summary")
            .unwrap();
        assert_eq!(summary.kind, RelationKind::View);
        assert_eq!(summary.columns.len(), 6);
        assert_eq!(summary.columns[0].name, "id");
        assert!(!summary.columns[0].nullable);
        assert_eq!(summary.columns[3].name, "org_slug");
        assert!(summary.columns[3].nullable); // LEFT JOIN makes org columns nullable
        assert_eq!(summary.columns[4].name, "org_tier");
        assert_eq!(summary.columns[4].sql_type.category, SqlTypeCategory::Enum);
        assert!(summary.columns[4].nullable);
        assert_eq!(summary.columns[5].name, "bio_text");
        assert!(!summary.columns[5].nullable); // COALESCE with literal is non-null

        let dir = tables.iter().find(|t| t.name == "org_directory").unwrap();
        assert_eq!(dir.kind, RelationKind::View);
        assert_eq!(dir.columns[0].name, "org_id");
        assert_eq!(dir.columns[1].name, "org_slug");
        assert_eq!(dir.columns[2].name, "member_count");
        assert_eq!(dir.columns[2].sql_type.normalized, "bigint");
        assert!(!dir.columns[2].nullable);

        let mat = tables.iter().find(|t| t.name == "org_stats").unwrap();
        assert_eq!(mat.kind, RelationKind::MaterializedView);
        assert_eq!(mat.columns.len(), 3);
        assert_eq!(mat.columns[2].name, "total_users");
        assert_eq!(mat.columns[2].sql_type.normalized, "bigint");
        assert!(!mat.columns[2].nullable);

        // Queries selecting and joining against views + materialized views infer exact types
        let queries_sql = r#"
-- name: GetUserSummary :one
SELECT * FROM active_user_summary WHERE id = $1;

-- name: JoinViewWithMaterializedView :many
SELECT d.org_id, d.member_count, s.total_users, o.tier
FROM org_directory d
INNER JOIN org_stats s ON s.id = d.org_id
INNER JOIN orgs o ON o.id = d.org_id
WHERE d.member_count >= $1;
"#;
        let queries = parser
            .parse_queries(queries_sql, &tables, &enums, "queries/views.sql")
            .unwrap();
        assert_eq!(queries.len(), 2);

        let get_summary = &queries[0];
        assert_eq!(get_summary.returns.len(), 6);
        assert_eq!(get_summary.params.len(), 1);
        assert_eq!(
            get_summary.params[0].sql_type.category,
            SqlTypeCategory::Number
        );

        let joined = &queries[1];
        assert_eq!(joined.returns.len(), 4);
        assert_eq!(joined.returns[1].sql_type.normalized, "bigint");
        assert_eq!(joined.returns[2].sql_type.normalized, "bigint");
        assert_eq!(joined.returns[3].sql_type.category, SqlTypeCategory::Enum);
        assert_eq!(joined.params[0].name, "member_count");
        assert_eq!(joined.params[0].sql_type.normalized, "bigint");

        // Unknown column on a view triggers diagnostic cleanly
        let err = parser
            .parse_queries(
                "-- name: BadViewCol :one\nSELECT ghost_col FROM active_user_summary;",
                &tables,
                &enums,
                "q.sql",
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("[unknown_column]"), "{err}");
    }

    #[test]
    fn resolves_forward_referenced_views_and_replace_view() {
        let schema = r#"
CREATE VIEW outer_v AS SELECT id, label FROM inner_v;

CREATE TABLE items (
  id INTEGER PRIMARY KEY,
  title TEXT NOT NULL
);

CREATE VIEW inner_v AS SELECT id, title AS label FROM items;

CREATE OR REPLACE VIEW inner_v AS SELECT id, title AS label FROM items;
"#;
        let parser = PostgresParser::new();
        let (tables, _) = parser.parse_schema(schema).unwrap();
        let inner_count = tables.iter().filter(|t| t.name == "inner_v").count();
        assert_eq!(inner_count, 1);
        let outer = tables.iter().find(|t| t.name == "outer_v").unwrap();
        assert_eq!(outer.columns.len(), 2);
        assert_eq!(outer.columns[0].name, "id");
        assert_eq!(outer.columns[0].sql_type.category, SqlTypeCategory::Number);
        assert_eq!(outer.columns[1].name, "label");
        assert_eq!(outer.columns[1].sql_type.category, SqlTypeCategory::String);
    }

    #[test]
    fn parses_mysql_and_sqlite_views_with_queries() {
        let mysql_schema = r#"
CREATE TABLE users (
  id INT AUTO_INCREMENT PRIMARY KEY,
  email VARCHAR(255) NOT NULL,
  is_active TINYINT(1) NOT NULL
);

CREATE OR REPLACE ALGORITHM = MERGE SQL SECURITY INVOKER VIEW active_users AS
SELECT id, email FROM users WHERE is_active = 1
WITH CASCADED CHECK OPTION;
"#;
        let mysql = MySqlParser::new();
        let (m_tables, m_enums) = mysql.parse_schema(mysql_schema).unwrap();
        let m_view = m_tables.iter().find(|t| t.name == "active_users").unwrap();
        assert_eq!(m_view.kind, RelationKind::View);
        assert_eq!(m_view.columns.len(), 2);
        assert_eq!(m_view.columns[1].sql_type.category, SqlTypeCategory::String);

        let m_queries = mysql
            .parse_queries(
                "-- name: FindActiveUser :one\nSELECT id, email FROM active_users WHERE email = ?;",
                &m_tables,
                &m_enums,
                "q.sql",
            )
            .unwrap();
        assert_eq!(m_queries[0].returns.len(), 2);
        assert_eq!(
            m_queries[0].params[0].sql_type.category,
            SqlTypeCategory::String
        );

        let sqlite_schema = r#"
CREATE TABLE tasks (
  id INTEGER PRIMARY KEY,
  title TEXT NOT NULL,
  done BOOLEAN NOT NULL
);

CREATE TEMP VIEW IF NOT EXISTS open_tasks AS
SELECT id, title FROM tasks WHERE done = 0;
"#;
        let sqlite = SqliteParser::new();
        let (s_tables, s_enums) = sqlite.parse_schema(sqlite_schema).unwrap();
        let s_view = s_tables.iter().find(|t| t.name == "open_tasks").unwrap();
        assert_eq!(s_view.kind, RelationKind::View);
        assert_eq!(s_view.columns.len(), 2);

        let s_queries = sqlite
            .parse_queries(
                "-- name: GetOpenTask :one\nSELECT * FROM open_tasks WHERE id = ?;",
                &s_tables,
                &s_enums,
                "q.sql",
            )
            .unwrap();
        assert_eq!(s_queries[0].returns.len(), 2);
        assert_eq!(
            s_queries[0].params[0].sql_type.category,
            SqlTypeCategory::Number
        );
    }
}
