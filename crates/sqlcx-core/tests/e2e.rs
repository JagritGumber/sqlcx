use sqlcx_core::{
    config::TargetConfig, generator::resolve_language, ir::SqlcxIR, parser::resolve_parser,
};

const SCHEMA_SQL: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/fixtures/schema.sql"
));
const USERS_SQL: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/fixtures/queries/users.sql"
));

#[test]
fn full_pipeline_fixture_snapshot() {
    let parser = resolve_parser("postgres").unwrap();
    let (tables, enums) = parser.parse_schema(SCHEMA_SQL).unwrap();
    let queries = parser
        .parse_queries(USERS_SQL, &tables, &enums, "queries/users.sql")
        .unwrap();
    let ir = SqlcxIR {
        tables,
        queries,
        enums,
    };

    let plugin = resolve_language("typescript", "typebox", "bun-sql").unwrap();
    let config = TargetConfig {
        language: "typescript".to_string(),
        out: "./src/db".to_string(),
        schema: "typebox".to_string(),
        driver: "bun-sql".to_string(),
        overrides: std::collections::HashMap::new(),
    };
    let files = plugin.generate(&ir, &config).unwrap();

    assert!(
        files.len() >= 2,
        "Expected at least 2 files (schema + queries), got {}",
        files.len()
    );
    assert!(
        !files.iter().any(|f| f.path.ends_with("client.ts")),
        "client.ts should no longer be generated"
    );

    for file in &files {
        let snapshot_name = file.path.replace("./", "").replace('/', "__");
        insta::assert_snapshot!(format!("e2e_{}", snapshot_name), &file.content);
    }
}

#[test]
fn ir_json_output_matches_ts_shape() {
    let parser = resolve_parser("postgres").unwrap();
    let (tables, enums) = parser.parse_schema(SCHEMA_SQL).unwrap();
    let ir = SqlcxIR {
        tables,
        queries: vec![],
        enums,
    };

    let json = serde_json::to_string_pretty(&ir).unwrap();
    assert!(
        json.contains("\"primaryKey\""),
        "Expected camelCase primaryKey"
    );
    assert!(
        json.contains("\"hasDefault\""),
        "Expected camelCase hasDefault"
    );
    assert!(
        !json.contains("\"primary_key\""),
        "Should not contain snake_case"
    );
    assert!(
        !json.contains("\"has_default\""),
        "Should not contain snake_case"
    );
}

#[test]
fn inline_annotations_generate_typed_schemas_across_targets() {
    let schema = r#"
CREATE TABLE documents (
  id SERIAL PRIMARY KEY,
  -- @enum("draft", "published", "archived")
  state TEXT NOT NULL DEFAULT 'draft',
  -- @json({ author: string, version: number, tags: string[], archived: boolean? })
  meta JSONB
);
"#;
    let parser = resolve_parser("postgres").unwrap();
    let (tables, enums) = parser.parse_schema(schema).unwrap();
    let ir = SqlcxIR {
        tables,
        queries: vec![],
        enums,
    };

    let tb_plugin = resolve_language("typescript", "typebox", "pg").unwrap();
    let tb_files = tb_plugin
        .generate(
            &ir,
            &TargetConfig {
                language: "typescript".to_string(),
                out: "./out".to_string(),
                schema: "typebox".to_string(),
                driver: "pg".to_string(),
                overrides: std::collections::HashMap::new(),
            },
        )
        .unwrap();
    let tb_schema = &tb_files
        .iter()
        .find(|f| f.path == "schema.ts")
        .unwrap()
        .content;
    assert!(tb_schema.contains(
        r#"Type.Union([Type.Literal("draft"), Type.Literal("published"), Type.Literal("archived")])"#
    ));
    assert!(tb_schema.contains(
        r#"Type.Object({ "archived": Type.Union([Type.Boolean(), Type.Null()]), "author": Type.String(), "tags": Type.Array(Type.String()), "version": Type.Number() })"#
    ));

    let zod_plugin = resolve_language("typescript", "zod", "pg").unwrap();
    let zod_files = zod_plugin
        .generate(
            &ir,
            &TargetConfig {
                language: "typescript".to_string(),
                out: "./out".to_string(),
                schema: "zod".to_string(),
                driver: "pg".to_string(),
                overrides: std::collections::HashMap::new(),
            },
        )
        .unwrap();
    let zod_schema = &zod_files
        .iter()
        .find(|f| f.path == "schema.ts")
        .unwrap()
        .content;
    assert!(zod_schema.contains(r#"z.enum(["draft", "published", "archived"])"#));
    assert!(zod_schema.contains(
        r#"z.object({ "archived":z.boolean().nullable(), "author":z.string(), "tags":z.array(z.string()), "version":z.number() })"#
    ));

    let py_plugin = resolve_language("python", "pydantic", "none").unwrap();
    let py_files = py_plugin
        .generate(
            &ir,
            &TargetConfig {
                language: "python".to_string(),
                out: "./out".to_string(),
                schema: "pydantic".to_string(),
                driver: "none".to_string(),
                overrides: std::collections::HashMap::new(),
            },
        )
        .unwrap();
    let py_models = &py_files
        .iter()
        .find(|f| f.path == "models.py")
        .unwrap()
        .content;
    assert!(py_models.contains("from typing import Any, Literal"));
    assert!(py_models.contains(r#"state: Literal["draft", "published", "archived"]"#));
    assert!(py_models.contains("meta: dict[str, Any] | None"));
}

#[test]
fn inner_join_with_qualified_where_param_snapshots_all_languages() {
    let schema = r#"
CREATE TABLE orgs (
  id SERIAL PRIMARY KEY,
  slug TEXT NOT NULL UNIQUE
);

CREATE TABLE users (
  id SERIAL PRIMARY KEY,
  org_id INTEGER NOT NULL REFERENCES orgs(id),
  name TEXT NOT NULL
);
"#;
    let queries_sql = r#"
-- name: FindMembersByOrgSlug :many
SELECT u.id AS user_id, u.name, o.slug AS org_slug
FROM users u
INNER JOIN orgs o ON u.org_id = o.id
WHERE o.slug = $1;
"#;

    let parser = resolve_parser("postgres").unwrap();
    let (tables, enums) = parser.parse_schema(schema).unwrap();
    let queries = parser
        .parse_queries(queries_sql, &tables, &enums, "queries/members.sql")
        .unwrap();
    let ir = SqlcxIR {
        tables,
        queries,
        enums,
    };

    let targets = [
        (
            "typescript",
            "typebox",
            "pg",
            "members.queries.ts",
            "join_ts_pg",
        ),
        (
            "python",
            "pydantic",
            "psycopg",
            "members_queries.py",
            "join_py_psycopg",
        ),
        (
            "go",
            "structs",
            "database-sql",
            "members.queries.go",
            "join_go_database_sql",
        ),
        (
            "rust",
            "serde",
            "sqlx",
            "members_queries.rs",
            "join_rust_sqlx",
        ),
    ];

    for (lang, schema_gen, driver, expected_file, snap_name) in targets {
        let plugin = resolve_language(lang, schema_gen, driver).unwrap();
        let files = plugin
            .generate(
                &ir,
                &TargetConfig {
                    language: lang.to_string(),
                    out: "./out".to_string(),
                    schema: schema_gen.to_string(),
                    driver: driver.to_string(),
                    overrides: std::collections::HashMap::new(),
                },
            )
            .unwrap();
        let file = files
            .iter()
            .find(|f| f.path == expected_file)
            .unwrap_or_else(|| panic!("missing {expected_file} for {lang}/{driver}"));
        insta::assert_snapshot!(snap_name, &file.content);
    }
}

#[test]
fn mysql_datetime_and_string_literals_codegen_end_to_end() {
    let schema = r#"
CREATE TABLE events (
  id BIGINT AUTO_INCREMENT PRIMARY KEY,
  title VARCHAR(255) NOT NULL,
  occurred_at DATETIME NOT NULL,
  active TINYINT(1) NOT NULL DEFAULT 1
);
"#;
    let queries_sql = r#"
-- name: FindActiveEvents :many
SELECT id, title, occurred_at FROM events WHERE title != 'why?' AND occurred_at >= ?;
"#;
    let parser = resolve_parser("mysql").unwrap();
    let (tables, enums) = parser.parse_schema(schema).unwrap();
    let queries = parser
        .parse_queries(queries_sql, &tables, &enums, "queries/events.sql")
        .unwrap();
    let ir = SqlcxIR {
        tables,
        queries,
        enums,
    };

    let rust_plugin = resolve_language("rust", "serde", "sqlx-mysql").unwrap();
    let rust_files = rust_plugin
        .generate(
            &ir,
            &TargetConfig {
                language: "rust".to_string(),
                out: "./out".to_string(),
                schema: "serde".to_string(),
                driver: "sqlx-mysql".to_string(),
                overrides: std::collections::HashMap::new(),
            },
        )
        .unwrap();
    let models_rs = &rust_files
        .iter()
        .find(|f| f.path == "models.rs")
        .unwrap()
        .content;
    let queries_rs = &rust_files
        .iter()
        .find(|f| f.path == "events_queries.rs")
        .unwrap()
        .content;
    assert!(models_rs.contains("pub occurred_at: chrono::NaiveDateTime,"));
    assert!(queries_rs.contains("occurred_at: chrono::NaiveDateTime"));
    assert!(queries_rs.contains("title != 'why?' AND occurred_at >= ?"));

    let py_plugin = resolve_language("python", "pydantic", "mysql-connector").unwrap();
    let py_files = py_plugin
        .generate(
            &ir,
            &TargetConfig {
                language: "python".to_string(),
                out: "./out".to_string(),
                schema: "pydantic".to_string(),
                driver: "mysql-connector".to_string(),
                overrides: std::collections::HashMap::new(),
            },
        )
        .unwrap();
    let models_py = &py_files
        .iter()
        .find(|f| f.path == "models.py")
        .unwrap()
        .content;
    let queries_py = &py_files
        .iter()
        .find(|f| f.path == "events_queries.py")
        .unwrap()
        .content;
    assert!(models_py.contains("from datetime import datetime"));
    assert!(models_py.contains("occurred_at: datetime"));
    assert!(queries_py.contains("title != 'why?' AND occurred_at >= %s"));
}

#[test]
fn invalid_inputs_produce_clear_diagnostics() {
    assert!(resolve_parser("oracle").is_err());
    assert!(resolve_language("ruby", "activerecord", "pg").is_err());
    assert!(resolve_language("typescript", "unknown-schema", "pg").is_err());
    assert!(resolve_language("rust", "serde", "unknown-driver").is_err());

    let parser = resolve_parser("postgres").unwrap();
    let (tables, enums) = parser
        .parse_schema(
            "CREATE TABLE users (id SERIAL PRIMARY KEY, org_id INT NOT NULL);\n\
             CREATE TABLE orgs (id SERIAL PRIMARY KEY, slug TEXT NOT NULL);",
        )
        .unwrap();

    for (sql, expected_substr) in [
        (
            "-- name: BadCross :many\nSELECT users.id, orgs.slug FROM users CROSS JOIN orgs;",
            "unsupported join flavor",
        ),
        (
            "-- name: BadNatural :many\nSELECT users.id, orgs.slug FROM users NATURAL JOIN orgs;",
            "unsupported join flavor",
        ),
        (
            "-- name: BadUsing :many\nSELECT users.id, orgs.slug FROM users JOIN orgs USING (id);",
            "unsupported join flavor",
        ),
        (
            "-- name: BadBareOuter :many\nSELECT users.id, orgs.slug FROM users OUTER JOIN orgs ON users.org_id = orgs.id;",
            "unsupported join flavor",
        ),
        (
            "-- name: BadStar :many\nSELECT * FROM users INNER JOIN orgs ON users.org_id = orgs.id;",
            "SELECT * across multi-table JOINs",
        ),
        (
            "-- name: BadCollision :many\nSELECT users.id, orgs.id FROM users INNER JOIN orgs ON users.org_id = orgs.id;",
            "produce the same field name",
        ),
        (
            "-- name: BadSingleQual :one\nSELECT wrong.id FROM users WHERE id = $1;",
            "unknown table qualifier",
        ),
    ] {
        let err = parser
            .parse_queries(sql, &tables, &enums, "bad.sql")
            .unwrap_err();
        assert!(
            err.to_string().contains(expected_substr),
            "expected `{expected_substr}` in error `{err}` for `{sql}`"
        );
    }
}
