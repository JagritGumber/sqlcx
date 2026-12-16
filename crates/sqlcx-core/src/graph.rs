//! Offline schema and query lineage graph builder.
//!
//! Traces:
//! - Table foreign key relationships (inline and table-level `REFERENCES`)
//! - View and materialized view dependencies on tables and other views
//! - Query read edges (`FROM`, `JOIN`, subqueries, CTE bodies) across tables and views
//! - Query write edges (`INSERT INTO`, `UPDATE`, `DELETE FROM`) across tables and views
//!
//! Renders deterministically as structured JSON, human-readable text, or a Mermaid
//! `flowchart LR` diagram.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::error::Result;
use crate::ir::{QueryCommand, RelationKind, SqlcxIR};
use crate::parser::cte::parse_with_clause;
use crate::parser::ddl::{
    extract_create_table_blocks, extract_create_view_blocks, read_sql_ident, split_table_body_items,
};
use crate::parser::{mask_sql_string_literals, resolve_parser, strip_ident_quotes};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[serde(rename_all = "snake_case")]
pub enum GraphNodeKind {
    Table,
    View,
    MaterializedView,
    Query,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[serde(rename_all = "snake_case")]
pub enum GraphEdgeKind {
    ForeignKey,
    ViewDependsOn,
    QueryReads,
    QueryWrites,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct GraphNode {
    pub id: String,
    pub kind: GraphNodeKind,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<QueryCommand>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub column_count: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "camelCase")]
pub struct GraphEdge {
    pub from: String,
    pub to: String,
    pub kind: GraphEdgeKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct GraphSummary {
    pub table_count: usize,
    pub view_count: usize,
    pub materialized_view_count: usize,
    pub query_count: usize,
    pub foreign_key_edge_count: usize,
    pub view_dependency_edge_count: usize,
    pub query_read_edge_count: usize,
    pub query_write_edge_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LineageGraph {
    pub parser: String,
    pub summary: GraphSummary,
    pub nodes: Vec<GraphNode>,
    pub edges: Vec<GraphEdge>,
}

impl LineageGraph {
    pub fn format_human(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("Parser: {}\n", self.parser));
        out.push_str(&format!(
            "Nodes: {} table(s), {} view(s), {} materialized view(s), {} query(s)\n",
            self.summary.table_count,
            self.summary.view_count,
            self.summary.materialized_view_count,
            self.summary.query_count
        ));
        out.push_str(&format!(
            "Edges: {} foreign key(s), {} view dependency(s), {} query read(s), {} query write(s)\n",
            self.summary.foreign_key_edge_count,
            self.summary.view_dependency_edge_count,
            self.summary.query_read_edge_count,
            self.summary.query_write_edge_count
        ));

        let fks: Vec<&GraphEdge> = self
            .edges
            .iter()
            .filter(|e| e.kind == GraphEdgeKind::ForeignKey)
            .collect();
        if !fks.is_empty() {
            out.push_str("\nForeign Keys:\n");
            for e in fks {
                if let Some(detail) = &e.detail {
                    out.push_str(&format!("  - {} -> {} ({detail})\n", e.from, e.to));
                } else {
                    out.push_str(&format!("  - {} -> {}\n", e.from, e.to));
                }
            }
        }

        let vdeps: Vec<&GraphEdge> = self
            .edges
            .iter()
            .filter(|e| e.kind == GraphEdgeKind::ViewDependsOn)
            .collect();
        if !vdeps.is_empty() {
            out.push_str("\nView Dependencies:\n");
            for e in vdeps {
                out.push_str(&format!("  - {} -> {}\n", e.from, e.to));
            }
        }

        let qedges: Vec<&GraphEdge> = self
            .edges
            .iter()
            .filter(|e| {
                matches!(
                    e.kind,
                    GraphEdgeKind::QueryReads | GraphEdgeKind::QueryWrites
                )
            })
            .collect();
        if !qedges.is_empty() {
            out.push_str("\nQuery Lineage:\n");
            for e in qedges {
                let verb = match e.kind {
                    GraphEdgeKind::QueryReads => "reads",
                    GraphEdgeKind::QueryWrites => "writes",
                    _ => "",
                };
                if let Some(detail) = &e.detail {
                    out.push_str(&format!("  - {} {verb} ({detail}) {}\n", e.from, e.to));
                } else {
                    out.push_str(&format!("  - {} {verb} {}\n", e.from, e.to));
                }
            }
        }

        out
    }

    pub fn format_mermaid(&self) -> String {
        let mut out = String::from("flowchart LR\n");

        for node in &self.nodes {
            let mid = mermaid_id(&node.id);
            let label = match node.kind {
                GraphNodeKind::Table => format!("table: {}", node.name),
                GraphNodeKind::View => format!("view: {}", node.name),
                GraphNodeKind::MaterializedView => format!("mview: {}", node.name),
                GraphNodeKind::Query => {
                    let cmd = match node.command {
                        Some(QueryCommand::One) => ":one",
                        Some(QueryCommand::Many) => ":many",
                        Some(QueryCommand::Exec) => ":exec",
                        Some(QueryCommand::ExecResult) => ":execresult",
                        Some(QueryCommand::BatchExec) => ":batchexec",
                        None => "",
                    };
                    if cmd.is_empty() {
                        format!("query: {}", node.name)
                    } else {
                        format!("query: {} ({cmd})", node.name)
                    }
                }
            };
            let escaped = label.replace('"', "'");
            match node.kind {
                GraphNodeKind::Table => out.push_str(&format!("  {mid}[\"{escaped}\"]\n")),
                GraphNodeKind::View => out.push_str(&format!("  {mid}([\"{escaped}\"])\n")),
                GraphNodeKind::MaterializedView => {
                    out.push_str(&format!("  {mid}[[\"{escaped}\"]]\n"))
                }
                GraphNodeKind::Query => out.push_str(&format!("  {mid}{{{{\"{escaped}\"}}}}\n")),
            }
        }

        for edge in &self.edges {
            let from_id = mermaid_id(&edge.from);
            let to_id = mermaid_id(&edge.to);
            match edge.kind {
                GraphEdgeKind::ForeignKey => {
                    let label = match &edge.detail {
                        Some(d) => format!("fk: {d}"),
                        None => "fk".to_string(),
                    };
                    out.push_str(&format!(
                        "  {from_id} -->|\"{}\"| {to_id}\n",
                        label.replace('"', "'")
                    ));
                }
                GraphEdgeKind::ViewDependsOn => {
                    out.push_str(&format!("  {from_id} -.->|\"depends_on\"| {to_id}\n"));
                }
                GraphEdgeKind::QueryReads => {
                    out.push_str(&format!("  {from_id} -->|\"reads\"| {to_id}\n"));
                }
                GraphEdgeKind::QueryWrites => {
                    let label = match &edge.detail {
                        Some(d) => format!("writes ({d})"),
                        None => "writes".to_string(),
                    };
                    out.push_str(&format!(
                        "  {from_id} ==>|\"{}\"| {to_id}\n",
                        label.replace('"', "'")
                    ));
                }
            }
        }

        out
    }
}

fn mermaid_id(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn relation_node_id(name: &str, kind: RelationKind) -> String {
    match kind {
        RelationKind::Table => format!("table:{name}"),
        RelationKind::View => format!("view:{name}"),
        RelationKind::MaterializedView => format!("materialized_view:{name}"),
    }
}

fn relation_node_kind(kind: RelationKind) -> GraphNodeKind {
    match kind {
        RelationKind::Table => GraphNodeKind::Table,
        RelationKind::View => GraphNodeKind::View,
        RelationKind::MaterializedView => GraphNodeKind::MaterializedView,
    }
}

// ── Foreign key extraction ───────────────────────────────────────────────────

static TABLE_FK_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)^(?:CONSTRAINT\s+(?:"[^"]+"|`[^`]+`|\[[^\]]+\]|\w+)\s+)?FOREIGN\s+KEY\s*\(([^)]+)\)\s*REFERENCES\s+(?:(?:"[^"]+"|`[^`]+`|\[[^\]]+\]|\w+)\.)?("[^"]+"|`[^`]+`|\[[^\]]+\]|\w+)(?:\s*\(([^)]+)\))?"#,
    )
    .unwrap()
});

static INLINE_REF_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)\bREFERENCES\s+(?:(?:"[^"]+"|`[^`]+`|\[[^\]]+\]|\w+)\.)?("[^"]+"|`[^`]+`|\[[^\]]+\]|\w+)(?:\s*\(([^)]+)\))?"#,
    )
    .unwrap()
});

#[derive(Debug, Clone)]
struct ForeignKeyEdge {
    from_table: String,
    to_table: String,
    detail: String,
}

fn parse_ident_list(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(|s| strip_ident_quotes(s).to_lowercase())
        .filter(|s| !s.is_empty())
        .collect()
}

fn extract_foreign_keys(schema_sql: &str) -> Vec<ForeignKeyEdge> {
    let mut fks = Vec::new();

    for block in extract_create_table_blocks(schema_sql) {
        for item in split_table_body_items(&block.body) {
            let trimmed = item.text.trim();
            if let Some(cap) = TABLE_FK_RE.captures(trimmed) {
                let from_cols = parse_ident_list(&cap[1]);
                let to_table = strip_ident_quotes(&cap[2]).to_lowercase();
                let to_cols = cap
                    .get(3)
                    .map(|m| parse_ident_list(m.as_str()))
                    .unwrap_or_default();
                let detail = if to_cols.is_empty() {
                    from_cols.join(", ")
                } else {
                    format!("{} -> {}", from_cols.join(", "), to_cols.join(", "))
                };
                fks.push(ForeignKeyEdge {
                    from_table: block.name.clone(),
                    to_table,
                    detail,
                });
                continue;
            }

            // Inline column `col TYPE ... REFERENCES target(col)`
            if let Some(cap) = INLINE_REF_RE.captures(trimmed)
                && let Some((col_name, _)) = read_sql_ident(trimmed, 0)
            {
                let col_lower = col_name.to_lowercase();
                if matches!(
                    col_lower.as_str(),
                    "constraint" | "foreign" | "primary" | "unique" | "check"
                ) {
                    continue;
                }
                let to_table = strip_ident_quotes(&cap[1]).to_lowercase();
                let to_cols = cap
                    .get(2)
                    .map(|m| parse_ident_list(m.as_str()))
                    .unwrap_or_default();
                let detail = if to_cols.is_empty() {
                    col_lower
                } else {
                    format!("{col_lower} -> {}", to_cols.join(", "))
                };
                fks.push(ForeignKeyEdge {
                    from_table: block.name.clone(),
                    to_table,
                    detail,
                });
            }
        }
    }

    fks
}

// ── Relation reference extraction for views and queries ──────────────────────

static READ_REL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)\b(?:FROM|JOIN|USING)\s+(?:ONLY\s+)?(?:(?:[`"\[]?[A-Za-z_][A-Za-z0-9_]*[`"\]]?)\.)?([`"\[]?[A-Za-z_][A-Za-z0-9_]*[`"\]]?)"#,
    )
    .unwrap()
});

static INSERT_WRITE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)\bINSERT\s+(?:(?:OR\s+(?:REPLACE|IGNORE|ABORT|FAIL|ROLLBACK)|IGNORE)\s+)?INTO\s+(?:(?:[`"\[]?[A-Za-z_][A-Za-z0-9_]*[`"\]]?)\.)?([`"\[]?[A-Za-z_][A-Za-z0-9_]*[`"\]]?)"#,
    )
    .unwrap()
});

static UPDATE_WRITE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)\bUPDATE\s+(?:ONLY\s+)?(?:(?:[`"\[]?[A-Za-z_][A-Za-z0-9_]*[`"\]]?)\.)?([`"\[]?[A-Za-z_][A-Za-z0-9_]*[`"\]]?)"#,
    )
    .unwrap()
});

static DELETE_WRITE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)\bDELETE\s+FROM\s+(?:ONLY\s+)?(?:(?:[`"\[]?[A-Za-z_][A-Za-z0-9_]*[`"\]]?)\.)?([`"\[]?[A-Za-z_][A-Za-z0-9_]*[`"\]]?)"#,
    )
    .unwrap()
});

fn collect_cte_names(sql: &str) -> HashSet<String> {
    parse_with_clause(sql, "<graph>")
        .ok()
        .flatten()
        .map(|parsed| parsed.ctes.into_iter().map(|c| c.name).collect())
        .unwrap_or_default()
}

fn extract_read_targets(
    sql: &str,
    known_relations: &HashMap<String, RelationKind>,
    excluded_ctes: &HashSet<String>,
) -> Vec<String> {
    let masked = mask_sql_string_literals(sql);
    // Avoid mistaking `DELETE FROM tbl` as a read of `tbl`
    let without_delete_from = DELETE_WRITE_RE.replace_all(&masked, "DELETE_TARGET ");
    let mut found = BTreeSet::new();

    for cap in READ_REL_RE.captures_iter(&without_delete_from) {
        let name = strip_ident_quotes(&cap[1]).to_lowercase();
        if !excluded_ctes.contains(&name) && known_relations.contains_key(&name) {
            found.insert(name);
        }
    }

    found.into_iter().collect()
}

fn extract_write_targets(
    sql: &str,
    known_relations: &HashMap<String, RelationKind>,
    excluded_ctes: &HashSet<String>,
) -> Vec<(String, &'static str)> {
    let masked = mask_sql_string_literals(sql);
    let mut found: BTreeSet<(String, &'static str)> = BTreeSet::new();

    for cap in INSERT_WRITE_RE.captures_iter(&masked) {
        let name = strip_ident_quotes(&cap[1]).to_lowercase();
        if !excluded_ctes.contains(&name) && known_relations.contains_key(&name) {
            found.insert((name, "insert"));
        }
    }
    for cap in UPDATE_WRITE_RE.captures_iter(&masked) {
        let name = strip_ident_quotes(&cap[1]).to_lowercase();
        if !excluded_ctes.contains(&name) && known_relations.contains_key(&name) {
            found.insert((name, "update"));
        }
    }
    for cap in DELETE_WRITE_RE.captures_iter(&masked) {
        let name = strip_ident_quotes(&cap[1]).to_lowercase();
        if !excluded_ctes.contains(&name) && known_relations.contains_key(&name) {
            found.insert((name, "delete"));
        }
    }

    found.into_iter().collect()
}

/// Build a deterministic [`LineageGraph`] from parsed [`SqlcxIR`] and raw schema SQL.
pub fn build_lineage_graph(parser_name: &str, schema_sql: &str, ir: &SqlcxIR) -> LineageGraph {
    let mut relation_kinds: HashMap<String, RelationKind> = HashMap::new();
    for table in &ir.tables {
        relation_kinds.insert(table.name.to_lowercase(), table.kind);
    }

    let mut nodes = Vec::new();
    let mut table_count = 0usize;
    let mut view_count = 0usize;
    let mut materialized_view_count = 0usize;

    for rel in &ir.tables {
        match rel.kind {
            RelationKind::Table => table_count += 1,
            RelationKind::View => view_count += 1,
            RelationKind::MaterializedView => materialized_view_count += 1,
        }
        nodes.push(GraphNode {
            id: relation_node_id(&rel.name, rel.kind),
            kind: relation_node_kind(rel.kind),
            name: rel.name.clone(),
            source_file: None,
            command: None,
            column_count: Some(rel.columns.len()),
        });
    }

    for q in &ir.queries {
        nodes.push(GraphNode {
            id: format!("query:{}", q.name),
            kind: GraphNodeKind::Query,
            name: q.name.clone(),
            source_file: Some(q.source_file.clone()),
            command: Some(q.command),
            column_count: None,
        });
    }

    nodes.sort_by(|a, b| (a.kind, &a.name).cmp(&(b.kind, &b.name)));

    let mut edge_set: BTreeSet<GraphEdge> = BTreeSet::new();

    // 1. Foreign key edges between tables
    for fk in extract_foreign_keys(schema_sql) {
        if let (Some(&from_kind), Some(&to_kind)) = (
            relation_kinds.get(&fk.from_table),
            relation_kinds.get(&fk.to_table),
        ) {
            edge_set.insert(GraphEdge {
                from: relation_node_id(&fk.from_table, from_kind),
                to: relation_node_id(&fk.to_table, to_kind),
                kind: GraphEdgeKind::ForeignKey,
                detail: Some(fk.detail),
            });
        }
    }

    // 2. View / materialized view dependency edges
    for view_block in extract_create_view_blocks(schema_sql) {
        let Some(&view_kind) = relation_kinds.get(&view_block.name) else {
            continue;
        };
        let mut excluded = collect_cte_names(&view_block.query_sql);
        excluded.insert(view_block.name.clone());
        let from_id = relation_node_id(&view_block.name, view_kind);
        for target in extract_read_targets(&view_block.query_sql, &relation_kinds, &excluded) {
            if let Some(&target_kind) = relation_kinds.get(&target) {
                edge_set.insert(GraphEdge {
                    from: from_id.clone(),
                    to: relation_node_id(&target, target_kind),
                    kind: GraphEdgeKind::ViewDependsOn,
                    detail: None,
                });
            }
        }
    }

    // 3. Query read and write lineage edges across tables and views
    for q in &ir.queries {
        let query_id = format!("query:{}", q.name);
        let ctes = collect_cte_names(&q.sql);

        for (target, op) in extract_write_targets(&q.sql, &relation_kinds, &ctes) {
            if let Some(&target_kind) = relation_kinds.get(&target) {
                edge_set.insert(GraphEdge {
                    from: query_id.clone(),
                    to: relation_node_id(&target, target_kind),
                    kind: GraphEdgeKind::QueryWrites,
                    detail: Some(op.to_string()),
                });
            }
        }

        for target in extract_read_targets(&q.sql, &relation_kinds, &ctes) {
            if let Some(&target_kind) = relation_kinds.get(&target) {
                edge_set.insert(GraphEdge {
                    from: query_id.clone(),
                    to: relation_node_id(&target, target_kind),
                    kind: GraphEdgeKind::QueryReads,
                    detail: None,
                });
            }
        }
    }

    let edges: Vec<GraphEdge> = edge_set.into_iter().collect();
    let foreign_key_edge_count = edges
        .iter()
        .filter(|e| e.kind == GraphEdgeKind::ForeignKey)
        .count();
    let view_dependency_edge_count = edges
        .iter()
        .filter(|e| e.kind == GraphEdgeKind::ViewDependsOn)
        .count();
    let query_read_edge_count = edges
        .iter()
        .filter(|e| e.kind == GraphEdgeKind::QueryReads)
        .count();
    let query_write_edge_count = edges
        .iter()
        .filter(|e| e.kind == GraphEdgeKind::QueryWrites)
        .count();

    LineageGraph {
        parser: parser_name.to_string(),
        summary: GraphSummary {
            table_count,
            view_count,
            materialized_view_count,
            query_count: ir.queries.len(),
            foreign_key_edge_count,
            view_dependency_edge_count,
            query_read_edge_count,
            query_write_edge_count,
        },
        nodes,
        edges,
    }
}

/// Parse raw schema and query SQL offline and build a deterministic [`LineageGraph`].
pub fn graph_sql(
    parser_name: &str,
    schema_sql: &str,
    query_sources: &[(String, String)],
) -> Result<LineageGraph> {
    let parser = resolve_parser(parser_name)?;
    let (tables, enums) = parser.parse_schema(schema_sql)?;
    let mut queries = Vec::new();
    for (file, sql) in query_sources {
        queries.extend(parser.parse_queries(sql, &tables, &enums, file)?);
    }
    let ir = SqlcxIR {
        tables,
        queries,
        enums,
    };
    Ok(build_lineage_graph(parser_name, schema_sql, &ir))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn traces_foreign_keys_view_dependencies_and_query_read_write_edges() {
        let schema = r#"
CREATE TABLE orgs (
  id SERIAL PRIMARY KEY,
  slug TEXT NOT NULL UNIQUE
);

CREATE TABLE users (
  id SERIAL PRIMARY KEY,
  org_id INTEGER NOT NULL REFERENCES orgs(id),
  email TEXT NOT NULL UNIQUE
);

CREATE TABLE posts (
  id SERIAL PRIMARY KEY,
  author_id INTEGER NOT NULL,
  title TEXT NOT NULL,
  CONSTRAINT fk_posts_author FOREIGN KEY (author_id) REFERENCES users(id)
);

CREATE VIEW user_posts AS
SELECT u.id AS user_id, u.email, p.id AS post_id, p.title
FROM users u
INNER JOIN posts p ON p.author_id = u.id;

CREATE MATERIALIZED VIEW org_post_totals AS
WITH per_user AS (
  SELECT user_id, COUNT(*) AS total
  FROM user_posts
  GROUP BY user_id
)
SELECT o.id, o.slug, COALESCE(SUM(pu.total), 0) AS total_posts
FROM orgs o
LEFT JOIN users u ON u.org_id = o.id
LEFT JOIN per_user pu ON pu.user_id = u.id
GROUP BY o.id, o.slug
WITH NO DATA;
"#;

        let queries = r#"
-- name: ListUserPosts :many
SELECT user_id, email, title FROM user_posts WHERE user_id = $1;

-- name: GetOrgTotals :one
SELECT id, slug, total_posts FROM org_post_totals WHERE id = $1;

-- name: CreatePost :one
INSERT INTO posts (author_id, title) VALUES ($1, $2) RETURNING id, title;

-- name: DeleteUserPosts :exec
DELETE FROM posts WHERE author_id = $1;
"#;

        let graph = graph_sql(
            "postgres",
            schema,
            &[("queries/blog.sql".to_string(), queries.to_string())],
        )
        .unwrap();

        assert_eq!(graph.summary.table_count, 3);
        assert_eq!(graph.summary.view_count, 1);
        assert_eq!(graph.summary.materialized_view_count, 1);
        assert_eq!(graph.summary.query_count, 4);
        assert_eq!(graph.summary.foreign_key_edge_count, 2);
        assert_eq!(graph.summary.view_dependency_edge_count, 5);
        assert_eq!(graph.summary.query_read_edge_count, 2);
        assert_eq!(graph.summary.query_write_edge_count, 2);

        // Verify foreign key edges
        assert!(graph.edges.iter().any(|e| {
            e.from == "table:users"
                && e.to == "table:orgs"
                && e.kind == GraphEdgeKind::ForeignKey
                && e.detail.as_deref() == Some("org_id -> id")
        }));
        assert!(graph.edges.iter().any(|e| {
            e.from == "table:posts"
                && e.to == "table:users"
                && e.kind == GraphEdgeKind::ForeignKey
                && e.detail.as_deref() == Some("author_id -> id")
        }));

        // Verify view & materialized view dependencies (CTE `per_user` is NOT a node)
        assert!(graph.edges.iter().any(|e| {
            e.from == "view:user_posts"
                && e.to == "table:users"
                && e.kind == GraphEdgeKind::ViewDependsOn
        }));
        assert!(graph.edges.iter().any(|e| {
            e.from == "materialized_view:org_post_totals"
                && e.to == "view:user_posts"
                && e.kind == GraphEdgeKind::ViewDependsOn
        }));

        // Verify query read/write edges
        assert!(graph.edges.iter().any(|e| {
            e.from == "query:ListUserPosts"
                && e.to == "view:user_posts"
                && e.kind == GraphEdgeKind::QueryReads
        }));
        assert!(graph.edges.iter().any(|e| {
            e.from == "query:GetOrgTotals"
                && e.to == "materialized_view:org_post_totals"
                && e.kind == GraphEdgeKind::QueryReads
        }));
        assert!(graph.edges.iter().any(|e| {
            e.from == "query:CreatePost"
                && e.to == "table:posts"
                && e.kind == GraphEdgeKind::QueryWrites
                && e.detail.as_deref() == Some("insert")
        }));
        assert!(graph.edges.iter().any(|e| {
            e.from == "query:DeleteUserPosts"
                && e.to == "table:posts"
                && e.kind == GraphEdgeKind::QueryWrites
                && e.detail.as_deref() == Some("delete")
        }));

        // Verify Mermaid output
        let mermaid = graph.format_mermaid();
        assert!(mermaid.starts_with("flowchart LR\n"), "{mermaid}");
        assert!(
            mermaid.contains("table_posts -->|\"fk: author_id -> id\"| table_users"),
            "{mermaid}"
        );
        assert!(
            mermaid.contains("view_user_posts -.->|\"depends_on\"| table_users"),
            "{mermaid}"
        );
        assert!(
            mermaid.contains("query_ListUserPosts -->|\"reads\"| view_user_posts"),
            "{mermaid}"
        );
        assert!(
            mermaid.contains("query_CreatePost ==>|\"writes (insert)\"| table_posts"),
            "{mermaid}"
        );
    }
}
