use sqlcx_core::{
    config::TargetConfig, formatter::format_sql_file, generator::resolve_language,
    graph::graph_sql, ir::SqlcxIR, linter::lint_sql, parser::resolve_parser,
    schema_diff::diff_schema_sql,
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

#[test]
fn outer_joins_and_single_table_qualified_snapshots_all_languages() {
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
-- name: ListUsersWithOptionalOrg :many
SELECT u.id AS user_id, u.name, o.slug AS org_slug
FROM users u
LEFT JOIN orgs o ON u.org_id = o.id
WHERE u.id = $1;

-- name: ListOrgsWithOptionalUser :many
SELECT u.name AS user_name, o.slug
FROM users u
RIGHT OUTER JOIN orgs o ON u.org_id = o.id;

-- name: FullOuterUserOrgs :many
SELECT u.name AS user_name, o.slug AS org_slug
FROM users u
FULL OUTER JOIN orgs o ON u.org_id = o.id;

-- name: GetUserQualified :one
SELECT u.id, u.name AS display_name
FROM users u
WHERE u.id = $1;
"#;

    let parser = resolve_parser("postgres").unwrap();
    let (tables, enums) = parser.parse_schema(schema).unwrap();
    let queries = parser
        .parse_queries(queries_sql, &tables, &enums, "queries/joins.sql")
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
            "joins.queries.ts",
            "outer_join_ts_pg",
        ),
        (
            "python",
            "pydantic",
            "psycopg",
            "joins_queries.py",
            "outer_join_py_psycopg",
        ),
        (
            "go",
            "structs",
            "database-sql",
            "joins.queries.go",
            "outer_join_go_database_sql",
        ),
        (
            "rust",
            "serde",
            "sqlx",
            "joins_queries.rs",
            "outer_join_rust_sqlx",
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
fn cte_queries_snapshots_all_languages() {
    let schema = r#"
CREATE TABLE orgs (
  id SERIAL PRIMARY KEY,
  slug TEXT NOT NULL UNIQUE
);

CREATE TABLE users (
  id SERIAL PRIMARY KEY,
  org_id INTEGER NOT NULL REFERENCES orgs(id),
  name TEXT NOT NULL,
  email TEXT NOT NULL UNIQUE
);
"#;
    let queries_sql = r#"
-- name: FindNamedMembersWithOrg :many
WITH matching_users AS (
  SELECT id, name, org_id FROM users WHERE name = $1
),
member_orgs AS (
  SELECT mu.id AS user_id, mu.name, o.slug
  FROM matching_users mu
  LEFT JOIN orgs o ON mu.org_id = o.id
)
SELECT user_id, name, slug FROM member_orgs WHERE slug = $2;

-- name: CreateUserAndReturn :one
WITH inserted (user_id, contact_email) AS (
  INSERT INTO users (org_id, name, email) VALUES ($1, $2, $3) RETURNING id, email
)
SELECT user_id, contact_email FROM inserted;
"#;

    let parser = resolve_parser("postgres").unwrap();
    let (tables, enums) = parser.parse_schema(schema).unwrap();
    let queries = parser
        .parse_queries(queries_sql, &tables, &enums, "queries/cte.sql")
        .unwrap();
    let ir = SqlcxIR {
        tables,
        queries,
        enums,
    };

    let targets = [
        ("typescript", "typebox", "pg", "cte.queries.ts", "cte_ts_pg"),
        (
            "python",
            "pydantic",
            "psycopg",
            "cte_queries.py",
            "cte_py_psycopg",
        ),
        ("go", "structs", "pgx", "cte.queries.go", "cte_go_pgx"),
        (
            "rust",
            "serde",
            "tokio-postgres",
            "cte_queries.rs",
            "cte_rust_tokio_postgres",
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
fn custom_type_overrides_and_complex_ddl_snapshots_all_languages() {
    let schema = r#"
CREATE TABLE IF NOT EXISTS public."invoices" (
  "tenant_id" UUID NOT NULL,
  "invoice_id" UUID NOT NULL DEFAULT gen_random_uuid(),
  "code" TEXT NOT NULL UNIQUE CHECK (length(trim("code")) > 0),
  "amount" NUMERIC(12, 2) NOT NULL DEFAULT 0.00 CHECK ("amount" >= 0),
  "note" TEXT DEFAULT 'a, b (NOT NULL)' CHECK ("note" IS NOT NULL OR "amount" > 0),
  "issued_at" TIMESTAMP(6) WITH TIME ZONE NOT NULL DEFAULT NOW(),
  "meta" JSONB DEFAULT '{}'::jsonb,
  "tag_ids" UUID[] NOT NULL,
  CONSTRAINT "pk_invoices" PRIMARY KEY ("tenant_id", "invoice_id"),
  CONSTRAINT "uq_tenant_code" UNIQUE ("tenant_id", "code")
);
"#;
    let queries_sql = r#"
-- name: GetInvoice :one
SELECT i.invoice_id, i.amount, i.note, i.issued_at, i.meta
FROM invoices i
WHERE i.tenant_id = $1 AND i.invoice_id = $2;
"#;

    let parser = resolve_parser("postgres").unwrap();
    let (tables, enums) = parser.parse_schema(schema).unwrap();
    assert_eq!(tables.len(), 1);
    assert_eq!(tables[0].primary_key, vec!["tenant_id", "invoice_id"]);
    assert_eq!(
        tables[0].unique_constraints,
        vec![
            vec!["code".to_string()],
            vec!["tenant_id".to_string(), "code".to_string()],
        ]
    );

    let queries = parser
        .parse_queries(queries_sql, &tables, &enums, "queries/invoices.sql")
        .unwrap();
    let ir = SqlcxIR {
        tables,
        queries,
        enums,
    };

    // TypeScript (Zod + pg)
    let ts_overrides = std::collections::HashMap::from([
        ("uuid".to_string(), "string".to_string()),
        ("numeric".to_string(), "string".to_string()),
    ]);
    let ts_files = resolve_language("typescript", "zod", "pg")
        .unwrap()
        .generate(
            &ir,
            &TargetConfig {
                language: "typescript".to_string(),
                out: "./out".to_string(),
                schema: "zod".to_string(),
                driver: "pg".to_string(),
                overrides: ts_overrides,
            },
        )
        .unwrap();
    let ts_schema = &ts_files
        .iter()
        .find(|f| f.path == "schema.ts")
        .unwrap()
        .content;
    insta::assert_snapshot!("overrides_ddl_ts_zod_schema", ts_schema);

    // Python (Pydantic)
    let py_overrides = std::collections::HashMap::from([
        ("uuid".to_string(), "str".to_string()),
        ("numeric".to_string(), "Decimal".to_string()),
        ("timestamp with time zone".to_string(), "str".to_string()),
        ("jsonb".to_string(), "str".to_string()),
    ]);
    let py_files = resolve_language("python", "pydantic", "none")
        .unwrap()
        .generate(
            &ir,
            &TargetConfig {
                language: "python".to_string(),
                out: "./out".to_string(),
                schema: "pydantic".to_string(),
                driver: "none".to_string(),
                overrides: py_overrides,
            },
        )
        .unwrap();
    let py_models = &py_files
        .iter()
        .find(|f| f.path == "models.py")
        .unwrap()
        .content;
    insta::assert_snapshot!("overrides_ddl_py_models", py_models);

    // Go (structs + database-sql)
    let go_overrides = std::collections::HashMap::from([
        ("uuid".to_string(), "uuid.UUID".to_string()),
        ("numeric".to_string(), "decimal.Decimal".to_string()),
        ("timestamp with time zone".to_string(), "string".to_string()),
        ("jsonb".to_string(), "string".to_string()),
    ]);
    let go_files = resolve_language("go", "structs", "database-sql")
        .unwrap()
        .generate(
            &ir,
            &TargetConfig {
                language: "go".to_string(),
                out: "./out".to_string(),
                schema: "structs".to_string(),
                driver: "database-sql".to_string(),
                overrides: go_overrides,
            },
        )
        .unwrap();
    let go_models = &go_files
        .iter()
        .find(|f| f.path == "models.go")
        .unwrap()
        .content;
    let go_queries = &go_files
        .iter()
        .find(|f| f.path == "invoices.queries.go")
        .unwrap()
        .content;
    assert!(!go_models.contains("\"time\""));
    assert!(!go_models.contains("\"encoding/json\""));
    assert!(!go_queries.contains("\"time\""));
    assert!(!go_queries.contains("\"encoding/json\""));
    insta::assert_snapshot!("overrides_ddl_go_models", go_models);
    insta::assert_snapshot!("overrides_ddl_go_queries", go_queries);

    // Rust (serde + sqlx)
    let rust_overrides = std::collections::HashMap::from([
        ("uuid".to_string(), "uuid::Uuid".to_string()),
        ("numeric".to_string(), "rust_decimal::Decimal".to_string()),
        ("timestamp with time zone".to_string(), "String".to_string()),
        ("jsonb".to_string(), "String".to_string()),
    ]);
    let rust_files = resolve_language("rust", "serde", "sqlx")
        .unwrap()
        .generate(
            &ir,
            &TargetConfig {
                language: "rust".to_string(),
                out: "./out".to_string(),
                schema: "serde".to_string(),
                driver: "sqlx".to_string(),
                overrides: rust_overrides,
            },
        )
        .unwrap();
    let rust_models = &rust_files
        .iter()
        .find(|f| f.path == "models.rs")
        .unwrap()
        .content;
    let rust_queries = &rust_files
        .iter()
        .find(|f| f.path == "invoices_queries.rs")
        .unwrap()
        .content;
    assert!(!rust_models.contains("use chrono;"));
    assert!(!rust_models.contains("use serde_json;"));
    insta::assert_snapshot!("overrides_ddl_rust_models", rust_models);
    insta::assert_snapshot!("overrides_ddl_rust_queries", rust_queries);
}

#[test]
fn complex_ddl_cte_and_outer_join_mysql_and_sqlite_end_to_end() {
    // MySQL
    let mysql_schema = r#"
CREATE TABLE `accounts` (
  `tenant_id` BIGINT UNSIGNED NOT NULL,
  `account_id` BIGINT UNSIGNED NOT NULL,
  `email` VARCHAR(255) NOT NULL UNIQUE,
  `created_at` DATETIME NOT NULL DEFAULT (CURRENT_TIMESTAMP),
  CONSTRAINT `pk_accounts` PRIMARY KEY (`tenant_id`, `account_id`),
  UNIQUE KEY `uq_tenant_email` (`tenant_id`, `email`(191))
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;

CREATE TABLE `profiles` (
  `account_id` BIGINT UNSIGNED PRIMARY KEY,
  `handle` VARCHAR(64) NOT NULL
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
"#;
    let mysql_queries = r#"
-- name: FindAccountProfile :one
WITH tenant_accounts AS (
  SELECT account_id, email FROM accounts WHERE tenant_id = ?
)
SELECT ta.account_id, ta.email, p.handle
FROM tenant_accounts ta
LEFT JOIN profiles p ON ta.account_id = p.account_id
WHERE ta.email = ?;
"#;
    let mysql_parser = resolve_parser("mysql").unwrap();
    let (m_tables, m_enums) = mysql_parser.parse_schema(mysql_schema).unwrap();
    let m_queries = mysql_parser
        .parse_queries(mysql_queries, &m_tables, &m_enums, "queries/accounts.sql")
        .unwrap();
    let m_ir = SqlcxIR {
        tables: m_tables,
        queries: m_queries,
        enums: m_enums,
    };
    let rust_mysql = resolve_language("rust", "serde", "sqlx-mysql")
        .unwrap()
        .generate(
            &m_ir,
            &TargetConfig {
                language: "rust".to_string(),
                out: "./out".to_string(),
                schema: "serde".to_string(),
                driver: "sqlx-mysql".to_string(),
                overrides: std::collections::HashMap::new(),
            },
        )
        .unwrap();
    let rust_mysql_q = &rust_mysql
        .iter()
        .find(|f| f.path == "accounts_queries.rs")
        .unwrap()
        .content;
    assert!(rust_mysql_q.contains("pub handle: Option<String>,"));
    assert!(rust_mysql_q.contains("tenant_id: i64, email: &str"));

    // SQLite
    let sqlite_schema = r#"
CREATE TABLE "accounts" (
  [tenant_id] INTEGER NOT NULL,
  [account_id] INTEGER NOT NULL,
  "email" TEXT NOT NULL UNIQUE,
  "created_at" DATETIME NOT NULL DEFAULT (datetime('now')),
  CONSTRAINT "pk_accounts" PRIMARY KEY ([tenant_id], [account_id])
) STRICT, WITHOUT ROWID;

CREATE TABLE "profiles" (
  [account_id] INTEGER PRIMARY KEY,
  "handle" TEXT NOT NULL
) STRICT;
"#;
    let sqlite_queries = r#"
-- name: FindAccountProfile :one
WITH tenant_accounts AS (
  SELECT account_id, email FROM accounts WHERE tenant_id = ?
)
SELECT ta.account_id, ta.email, p.handle
FROM tenant_accounts ta
LEFT JOIN profiles p ON ta.account_id = p.account_id
WHERE ta.email = ?;
"#;
    let sqlite_parser = resolve_parser("sqlite").unwrap();
    let (s_tables, s_enums) = sqlite_parser.parse_schema(sqlite_schema).unwrap();
    let s_queries = sqlite_parser
        .parse_queries(sqlite_queries, &s_tables, &s_enums, "queries/accounts.sql")
        .unwrap();
    let s_ir = SqlcxIR {
        tables: s_tables,
        queries: s_queries,
        enums: s_enums,
    };
    let ts_sqlite = resolve_language("typescript", "typebox", "better-sqlite3")
        .unwrap()
        .generate(
            &s_ir,
            &TargetConfig {
                language: "typescript".to_string(),
                out: "./out".to_string(),
                schema: "typebox".to_string(),
                driver: "better-sqlite3".to_string(),
                overrides: std::collections::HashMap::new(),
            },
        )
        .unwrap();
    let ts_sqlite_q = &ts_sqlite
        .iter()
        .find(|f| f.path == "accounts.queries.ts")
        .unwrap()
        .content;
    assert!(ts_sqlite_q.contains("handle: string | null;"));
    assert!(ts_sqlite_q.contains("tenant_id: number;"));
    assert!(ts_sqlite_q.contains("email: string;"));
}

#[test]
fn aggregates_expressions_and_nullable_joins_snapshots_all_languages() {
    let schema = r#"
CREATE TABLE orgs (
  id SERIAL PRIMARY KEY,
  slug TEXT NOT NULL UNIQUE
);

CREATE TABLE users (
  id SERIAL PRIMARY KEY,
  org_id INTEGER NOT NULL REFERENCES orgs(id),
  name TEXT NOT NULL,
  bio TEXT
);

CREATE TABLE payments (
  id SERIAL PRIMARY KEY,
  org_id INTEGER NOT NULL REFERENCES orgs(id),
  amount NUMERIC(12, 2) NOT NULL,
  paid_at TIMESTAMPTZ NOT NULL,
  memo TEXT
);
"#;
    let queries_sql = r#"
-- name: OrgBillingSummary :many
SELECT
  o.id AS org_id,
  CAST(o.id AS TEXT) AS org_id_text,
  COUNT(p.id) AS payment_count,
  COALESCE(SUM(p.amount), 0) AS total_paid,
  AVG(p.amount) AS avg_payment,
  MIN(p.paid_at) AS first_paid_at,
  MAX(p.memo) AS last_memo,
  CASE WHEN COUNT(p.id) > 0 THEN 'paying' ELSE 'free' END AS billing_state
FROM orgs o
LEFT JOIN payments p ON p.org_id = o.id
GROUP BY o.id;

-- name: HasOrgPayments :one
SELECT EXISTS (SELECT 1 FROM payments WHERE org_id = $1) AS has_payments;

-- name: ListUserProfilesWithOptionalOrg :many
SELECT
  u.id::bigint AS user_id,
  COALESCE(u.bio, 'No bio') AS bio_display,
  o.slug AS org_slug,
  COALESCE(o.slug, 'unassigned') AS org_label
FROM users u
LEFT JOIN orgs o ON u.org_id = o.id
WHERE u.id = $1;
"#;

    let parser = resolve_parser("postgres").unwrap();
    let (tables, enums) = parser.parse_schema(schema).unwrap();
    let queries = parser
        .parse_queries(queries_sql, &tables, &enums, "queries/analytics.sql")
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
            "analytics.queries.ts",
            "expr_agg_ts_pg",
        ),
        (
            "python",
            "pydantic",
            "psycopg",
            "analytics_queries.py",
            "expr_agg_py_psycopg",
        ),
        (
            "go",
            "structs",
            "database-sql",
            "analytics.queries.go",
            "expr_agg_go_database_sql",
        ),
        (
            "rust",
            "serde",
            "sqlx",
            "analytics_queries.rs",
            "expr_agg_rust_sqlx",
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
fn compound_union_queries_snapshots_all_languages() {
    let schema = r#"
CREATE TABLE users (
  id INTEGER PRIMARY KEY,
  name TEXT NOT NULL,
  bio TEXT
);

CREATE TABLE orgs (
  id BIGINT PRIMARY KEY,
  slug TEXT NOT NULL,
  description TEXT
);
"#;
    let queries_sql = r#"
-- name: SearchDirectory :many
SELECT id, name AS label, bio AS detail FROM users WHERE name = $1
UNION ALL
SELECT id, slug, description FROM orgs WHERE slug = $2
ORDER BY id;

-- name: SharedLabels :many
SELECT name AS label FROM users
INTERSECT
SELECT slug FROM orgs;

-- name: UserOnlyLabels :many
SELECT name AS label, NULL AS fallback_slug FROM users
EXCEPT
SELECT slug, slug FROM orgs;
"#;

    let parser = resolve_parser("postgres").unwrap();
    let (tables, enums) = parser.parse_schema(schema).unwrap();
    let queries = parser
        .parse_queries(queries_sql, &tables, &enums, "queries/directory.sql")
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
            "directory.queries.ts",
            "union_ts_pg",
        ),
        (
            "python",
            "pydantic",
            "asyncpg",
            "directory_queries.py",
            "union_py_asyncpg",
        ),
        (
            "go",
            "structs",
            "pgx",
            "directory.queries.go",
            "union_go_pgx",
        ),
        (
            "rust",
            "serde",
            "tokio-postgres",
            "directory_queries.rs",
            "union_rust_tokio_postgres",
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
fn mysql_and_sqlite_expressions_and_union_codegen_end_to_end() {
    // MySQL
    let mysql_schema = r#"
CREATE TABLE users (id INT PRIMARY KEY, name VARCHAR(255) NOT NULL, bio TEXT);
CREATE TABLE orgs (id BIGINT PRIMARY KEY, slug VARCHAR(255) NOT NULL);
"#;
    let mysql_queries = r#"
-- name: DirectoryFeed :many
SELECT id, COALESCE(bio, name) AS display_name, CAST(id AS SIGNED) AS wide_id FROM users WHERE name = ?
UNION ALL
SELECT id, slug, id FROM orgs WHERE slug = ?;
"#;
    let mysql_parser = resolve_parser("mysql").unwrap();
    let (m_tables, m_enums) = mysql_parser.parse_schema(mysql_schema).unwrap();
    let m_queries = mysql_parser
        .parse_queries(mysql_queries, &m_tables, &m_enums, "queries/feed.sql")
        .unwrap();
    let m_ir = SqlcxIR {
        tables: m_tables,
        queries: m_queries,
        enums: m_enums,
    };
    let rust_mysql = resolve_language("rust", "serde", "sqlx-mysql")
        .unwrap()
        .generate(
            &m_ir,
            &TargetConfig {
                language: "rust".to_string(),
                out: "./out".to_string(),
                schema: "serde".to_string(),
                driver: "sqlx-mysql".to_string(),
                overrides: std::collections::HashMap::new(),
            },
        )
        .unwrap();
    let rust_q = &rust_mysql
        .iter()
        .find(|f| f.path == "feed_queries.rs")
        .unwrap()
        .content;
    assert!(rust_q.contains("pub id: i64,"));
    assert!(rust_q.contains("pub display_name: String,"));
    assert!(rust_q.contains("pub wide_id: i64,"));
    assert!(rust_q.contains("name: &str, slug: &str"));

    // SQLite
    let sqlite_schema = r#"
CREATE TABLE items (id INTEGER PRIMARY KEY, price REAL NOT NULL, note TEXT);
"#;
    let sqlite_queries = r#"
-- name: ItemStats :one
SELECT
  COUNT(*) AS item_count,
  COALESCE(SUM(price), 0.0) AS total_price,
  AVG(price) AS avg_price,
  EXISTS (SELECT 1 FROM items WHERE id = ?) AS item_exists
FROM items;
"#;
    let sqlite_parser = resolve_parser("sqlite").unwrap();
    let (s_tables, s_enums) = sqlite_parser.parse_schema(sqlite_schema).unwrap();
    let s_queries = sqlite_parser
        .parse_queries(sqlite_queries, &s_tables, &s_enums, "queries/items.sql")
        .unwrap();
    let s_ir = SqlcxIR {
        tables: s_tables,
        queries: s_queries,
        enums: s_enums,
    };
    let go_sqlite = resolve_language("go", "structs", "database-sql-sqlite")
        .unwrap()
        .generate(
            &s_ir,
            &TargetConfig {
                language: "go".to_string(),
                out: "./out".to_string(),
                schema: "structs".to_string(),
                driver: "database-sql-sqlite".to_string(),
                overrides: std::collections::HashMap::new(),
            },
        )
        .unwrap();
    let go_q = &go_sqlite
        .iter()
        .find(|f| f.path == "items.queries.go")
        .unwrap()
        .content;
    assert!(go_q.contains("ItemCount int64"));
    assert!(go_q.contains("TotalPrice float64"));
    assert!(go_q.contains("AvgPrice *float64"));
    assert!(go_q.contains("ItemExists bool"));
}

#[test]
fn window_functions_and_scalar_subqueries_snapshots_all_languages() {
    let schema = r#"
CREATE TABLE orgs (
  id SERIAL PRIMARY KEY,
  slug TEXT NOT NULL UNIQUE
);

CREATE TABLE sales (
  id BIGSERIAL PRIMARY KEY,
  org_id INTEGER NOT NULL REFERENCES orgs(id),
  amount NUMERIC(10, 2) NOT NULL,
  note TEXT,
  settled BOOLEAN NOT NULL DEFAULT true,
  recorded_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
"#;
    let queries_sql = r#"
-- name: OrgSalesLeaderboard :many
SELECT
  s.id,
  ROW_NUMBER() OVER (PARTITION BY s.org_id ORDER BY s.recorded_at DESC) AS row_num,
  RANK() OVER (PARTITION BY s.org_id ORDER BY s.amount DESC) AS amount_rank,
  DENSE_RANK() OVER (ORDER BY s.amount DESC) AS dense_rank_val,
  LAG(s.amount) OVER (PARTITION BY s.org_id ORDER BY s.recorded_at) AS prev_amount,
  LEAD(s.amount, 1, 0) OVER (PARTITION BY s.org_id ORDER BY s.recorded_at) AS next_amount,
  FIRST_VALUE(s.recorded_at) OVER (PARTITION BY s.org_id ORDER BY s.recorded_at) AS first_recorded_at,
  LAST_VALUE(s.note) OVER (PARTITION BY s.org_id ORDER BY s.recorded_at) AS last_note,
  (SELECT o.slug FROM orgs o WHERE o.id = s.org_id LIMIT 1) AS org_slug,
  (SELECT COUNT(*) FROM sales s2 WHERE s2.org_id = s.org_id AND s2.settled = $1) AS settled_count
FROM sales s
WHERE s.org_id = $2;
"#;

    let parser = resolve_parser("postgres").unwrap();
    let (tables, enums) = parser.parse_schema(schema).unwrap();
    let queries = parser
        .parse_queries(queries_sql, &tables, &enums, "queries/leaderboard.sql")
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
            "leaderboard.queries.ts",
            "window_subquery_ts_pg",
        ),
        (
            "python",
            "pydantic",
            "psycopg",
            "leaderboard_queries.py",
            "window_subquery_py_psycopg",
        ),
        (
            "go",
            "structs",
            "pgx",
            "leaderboard.queries.go",
            "window_subquery_go_pgx",
        ),
        (
            "rust",
            "serde",
            "sqlx",
            "leaderboard_queries.rs",
            "window_subquery_rust_sqlx",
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
fn reserved_keywords_and_batchexec_snapshots_all_languages() {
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

-- name: InsertMatches :batchexec
INSERT INTO "match" ("type", "from", "default", "range", "self")
VALUES ($1, $2, $3, $4, $5);
"#;

    let parser = resolve_parser("postgres").unwrap();
    let (tables, enums) = parser.parse_schema(schema).unwrap();
    let queries = parser
        .parse_queries(queries_sql, &tables, &enums, "queries/match.sql")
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
            "match.queries.ts",
            "reserved_kw_ts_pg",
        ),
        (
            "python",
            "pydantic",
            "asyncpg",
            "models.py",
            "reserved_kw_py_models",
        ),
        (
            "python",
            "pydantic",
            "asyncpg",
            "match_queries.py",
            "reserved_kw_py_asyncpg",
        ),
        (
            "go",
            "structs",
            "database-sql",
            "match.queries.go",
            "reserved_kw_go_database_sql",
        ),
        (
            "rust",
            "serde",
            "sqlx",
            "models.rs",
            "reserved_kw_rust_models",
        ),
        (
            "rust",
            "serde",
            "sqlx",
            "match_queries.rs",
            "reserved_kw_rust_sqlx",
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
fn schema_diff_and_migration_plan_golden_snapshots() {
    let from_sql = r#"
CREATE TYPE user_status AS ENUM ('active', 'inactive');
CREATE TYPE legacy_role AS ENUM ('guest', 'member');

CREATE TABLE users (
  id SERIAL PRIMARY KEY,
  email TEXT NOT NULL,
  bio TEXT,
  legacy_token TEXT
);

CREATE TABLE deprecated_sessions (
  id SERIAL PRIMARY KEY,
  user_id INTEGER NOT NULL
);
"#;

    let to_sql = r#"
CREATE TYPE user_status AS ENUM ('active', 'inactive', 'suspended');
CREATE TYPE billing_plan AS ENUM ('free', 'team', 'enterprise');

CREATE TABLE users (
  id SERIAL PRIMARY KEY,
  email TEXT,
  bio TEXT NOT NULL,
  plan billing_plan NOT NULL DEFAULT 'free',
  points BIGINT NOT NULL
);

CREATE TABLE workspaces (
  id SERIAL PRIMARY KEY,
  owner_id INTEGER NOT NULL,
  slug TEXT NOT NULL UNIQUE
);
"#;

    let diff = diff_schema_sql("postgres", from_sql, to_sql).unwrap();
    insta::assert_snapshot!("schema_diff_postgres_human", diff.format_human());
    insta::assert_snapshot!("schema_diff_postgres_sql", diff.format_migration_sql());
    insta::assert_snapshot!(
        "schema_diff_postgres_json",
        serde_json::to_string_pretty(&diff).unwrap()
    );
}

#[test]
fn upserts_cross_target_golden_snapshots() {
    let pg_schema = r#"
CREATE TYPE user_status AS ENUM ('active', 'inactive');

CREATE TABLE users (
  id SERIAL PRIMARY KEY,
  email TEXT NOT NULL UNIQUE,
  name TEXT NOT NULL,
  bio TEXT,
  status user_status NOT NULL DEFAULT 'active'
);
"#;

    let pg_queries = r#"
-- name: UpsertUser :one
-- @param $3 initial_bio
-- @param $4 fallback_bio
INSERT INTO users AS u (email, name, bio)
VALUES ($1, $2, $3)
ON CONFLICT (email)
DO UPDATE SET
  name = EXCLUDED.name,
  bio = COALESCE($4, u.bio)
WHERE u.status = $5
RETURNING u.id, u.email, COALESCE(u.bio, '') AS bio_text, (xmax = 0) AS inserted;

-- name: InsertUserIfAbsent :one
INSERT INTO users (email, name)
VALUES ($1, $2)
ON CONFLICT (email) DO NOTHING
RETURNING id, email, name;
"#;

    let parser = resolve_parser("postgres").unwrap();
    let (tables, enums) = parser.parse_schema(pg_schema).unwrap();
    let queries = parser
        .parse_queries(pg_queries, &tables, &enums, "queries/upserts.sql")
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
            "upserts.queries.ts",
            "upsert_ts_pg",
        ),
        (
            "python",
            "pydantic",
            "psycopg",
            "upserts_queries.py",
            "upsert_py_psycopg",
        ),
        (
            "go",
            "structs",
            "pgx",
            "upserts.queries.go",
            "upsert_go_pgx",
        ),
        (
            "rust",
            "serde",
            "sqlx",
            "upserts_queries.rs",
            "upsert_rust_sqlx",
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

    // Also verify MySQL ON DUPLICATE KEY UPDATE and SQLite ON CONFLICT RETURNING end-to-end
    let mysql_schema = "CREATE TABLE users (id INT AUTO_INCREMENT PRIMARY KEY, email VARCHAR(255) NOT NULL UNIQUE, name VARCHAR(255) NOT NULL, bio TEXT);";
    let mysql_sql = "-- name: UpsertMysqlUser :execresult\n-- @param $3 initial_bio\n-- @param $4 updated_bio\nINSERT INTO users (email, name, bio) VALUES (?, ?, ?) ON DUPLICATE KEY UPDATE name = VALUES(name), bio = COALESCE(?, bio);";
    let mysql_parser = resolve_parser("mysql").unwrap();
    let (mt, me) = mysql_parser.parse_schema(mysql_schema).unwrap();
    let mq = mysql_parser
        .parse_queries(mysql_sql, &mt, &me, "queries/users.sql")
        .unwrap();
    assert_eq!(mq[0].params.len(), 4);
    assert_eq!(mq[0].params[3].name, "updated_bio");

    let sqlite_schema = "CREATE TABLE users (id INTEGER PRIMARY KEY AUTOINCREMENT, email TEXT NOT NULL UNIQUE, name TEXT NOT NULL);";
    let sqlite_sql = "-- name: UpsertSqliteUser :one\nINSERT INTO users (email, name) VALUES (?, ?) ON CONFLICT (email) DO UPDATE SET name = excluded.name RETURNING id, email, name;";
    let sqlite_parser = resolve_parser("sqlite").unwrap();
    let (st, se) = sqlite_parser.parse_schema(sqlite_schema).unwrap();
    let sq = sqlite_parser
        .parse_queries(sqlite_sql, &st, &se, "queries/users.sql")
        .unwrap();
    assert_eq!(sq[0].params.len(), 2);
    assert_eq!(sq[0].returns.len(), 3);
}

#[test]
fn array_and_slice_params_cross_target_golden_snapshots() {
    let schema = r#"
CREATE TABLE users (
  id SERIAL PRIMARY KEY,
  email TEXT NOT NULL UNIQUE,
  name TEXT NOT NULL,
  tags TEXT[]
);
"#;

    let queries_sql = r#"
-- name: FindUsersByIdsAndTag :many
SELECT id, email, name
FROM users
WHERE id = ANY($1) AND $2 = ANY(tags);

-- name: FindUsersByIdSlice :many
SELECT id, email, name
FROM users
WHERE id IN (sqlc.slice('user_ids')) AND name = $1;
"#;

    let parser = resolve_parser("postgres").unwrap();
    let (tables, enums) = parser.parse_schema(schema).unwrap();
    let queries = parser
        .parse_queries(queries_sql, &tables, &enums, "queries/arrays.sql")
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
            "arrays.queries.ts",
            "array_slice_ts_pg",
        ),
        (
            "python",
            "pydantic",
            "asyncpg",
            "arrays_queries.py",
            "array_slice_py_asyncpg",
        ),
        (
            "go",
            "structs",
            "pgx",
            "arrays.queries.go",
            "array_slice_go_pgx",
        ),
        (
            "rust",
            "serde",
            "sqlx",
            "arrays_queries.rs",
            "array_slice_rust_sqlx",
        ),
        (
            "rust",
            "serde",
            "tokio-postgres",
            "arrays_queries.rs",
            "array_slice_rust_tokio_postgres",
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

    // Verify SQLite positional `?` + sqlc.slice across TS/Python/Go/Rust SQLite drivers
    let sqlite_schema =
        "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL, active BOOLEAN NOT NULL);";
    let sqlite_sql = "-- name: FindActiveUsersInIds :many\nSELECT id, name FROM users WHERE id IN (sqlc.slice('ids')) AND active = ?;";
    let sqlite_parser = resolve_parser("sqlite").unwrap();
    let (st, se) = sqlite_parser.parse_schema(sqlite_schema).unwrap();
    let sq = sqlite_parser
        .parse_queries(sqlite_sql, &st, &se, "queries/users.sql")
        .unwrap();
    let sqlite_ir = SqlcxIR {
        tables: st,
        queries: sq,
        enums: se,
    };

    for (lang, schema_gen, driver, expected_file, needle) in [
        (
            "typescript",
            "typebox",
            "better-sqlite3",
            "users.queries.ts",
            "db.prepare(querySql).all(...values)",
        ),
        (
            "python",
            "pydantic",
            "sqlite3",
            "users_queries.py",
            "conn.execute(sql, tuple(values))",
        ),
        (
            "go",
            "structs",
            "database-sql-sqlite",
            "users.queries.go",
            "q.db.QueryContext(ctx, queryBuf.String(), queryArgs...)",
        ),
        (
            "rust",
            "serde",
            "sqlx-sqlite",
            "users_queries.rs",
            "sqlx::QueryBuilder<sqlx::Sqlite>",
        ),
    ] {
        let plugin = resolve_language(lang, schema_gen, driver).unwrap();
        let files = plugin
            .generate(
                &sqlite_ir,
                &TargetConfig {
                    language: lang.to_string(),
                    out: "./out".to_string(),
                    schema: schema_gen.to_string(),
                    driver: driver.to_string(),
                    overrides: std::collections::HashMap::new(),
                },
            )
            .unwrap();
        let file = files.iter().find(|f| f.path == expected_file).unwrap();
        assert!(
            file.content.contains(needle),
            "expected `{needle}` for {lang}/{driver}, got:\n{}",
            file.content
        );
    }
}

#[test]
fn offline_linter_golden_snapshots() {
    let schema = r#"
CREATE TABLE users (
  id SERIAL PRIMARY KEY,
  email TEXT NOT NULL UNIQUE,
  name TEXT NOT NULL,
  bio TEXT,
  created_at TIMESTAMP NOT NULL DEFAULT NOW()
);

CREATE TABLE posts (
  id SERIAL PRIMARY KEY,
  user_id INTEGER NOT NULL REFERENCES users(id),
  title TEXT NOT NULL,
  body TEXT NOT NULL
);

CREATE TABLE comments (
  id SERIAL PRIMARY KEY,
  post_id INTEGER NOT NULL,
  body TEXT NOT NULL
);

CREATE TABLE stale_audit (
  id SERIAL PRIMARY KEY,
  event TEXT NOT NULL
);
"#;

    let queries = r#"
-- name: WipePosts :exec
DELETE FROM posts;

-- name: BadJoinStar :many
SELECT * FROM users u INNER JOIN posts p ON u.id = p.user_id;

-- name: ListCommentIds :many
SELECT id FROM comments WHERE post_id = $1;

-- name: DuplicateRangeParams :many
SELECT id, email FROM users WHERE created_at > $1 AND created_at < $2;

-- name: DuplicateOverrideParams :many
-- @param $1 key
-- @param $2 key
SELECT id, email FROM users WHERE id = $1 OR email = $2;
"#;

    let report = lint_sql(
        "postgres",
        schema,
        &[("queries/app.sql".to_string(), queries.to_string())],
    )
    .unwrap();
    insta::assert_snapshot!("lint_report_human", report.format_human());
    insta::assert_snapshot!(
        "lint_report_json",
        serde_json::to_string_pretty(&report).unwrap()
    );
}

#[test]
fn destructive_diff_safety_golden_snapshots() {
    let from_sql = r#"
CREATE TYPE role_kind AS ENUM ('owner', 'admin', 'member');
CREATE TYPE old_status AS ENUM ('a', 'b');

CREATE TABLE users (
  id SERIAL PRIMARY KEY,
  email VARCHAR(255) NOT NULL,
  score BIGINT NOT NULL,
  bio TEXT,
  legacy_code TEXT
);

CREATE TABLE deprecated_tokens (
  id SERIAL PRIMARY KEY,
  token TEXT NOT NULL
);
"#;

    let to_sql = r#"
CREATE TYPE role_kind AS ENUM ('owner', 'member');

CREATE TABLE users (
  id SERIAL PRIMARY KEY,
  email VARCHAR(64) NOT NULL,
  score INTEGER NOT NULL,
  bio TEXT NOT NULL,
  tenant_id INTEGER NOT NULL
);
"#;

    let diff = diff_schema_sql("postgres", from_sql, to_sql).unwrap();
    let analysis = diff.analyze_destructive();
    assert!(!analysis.safe);
    insta::assert_snapshot!("destructive_safety_human", analysis.format_human());
    insta::assert_snapshot!(
        "destructive_safety_json",
        serde_json::to_string_pretty(&analysis).unwrap()
    );
}

#[test]
fn named_params_cross_target_golden_snapshots() {
    let schema = r#"
CREATE TABLE users (
  id SERIAL PRIMARY KEY,
  email TEXT NOT NULL UNIQUE,
  name TEXT NOT NULL,
  bio TEXT,
  is_active BOOLEAN NOT NULL DEFAULT TRUE
);
"#;

    let queries_sql = r#"
-- name: SearchUsers :many
SELECT id, email, name, bio
FROM users
WHERE (sqlc.narg('email_filter') IS NULL OR email = sqlc.narg('email_filter'))
  AND is_active = @active
  AND bio = sqlc.arg('required_bio')
LIMIT sqlc.arg('page_limit') OFFSET @page_offset;

-- name: PatchUserProfile :one
UPDATE users
SET name = COALESCE(sqlc.narg('name'), name),
    bio = COALESCE(sqlc.narg('bio'), bio)
WHERE id = @user_id
RETURNING id, email, name, bio;
"#;

    let parser = resolve_parser("postgres").unwrap();
    let (tables, enums) = parser.parse_schema(schema).unwrap();
    let queries = parser
        .parse_queries(queries_sql, &tables, &enums, "queries/named.sql")
        .unwrap();
    let ir = SqlcxIR {
        tables,
        queries,
        enums,
    };

    for (lang, schema_gen, driver, expected_file, snap_name) in [
        (
            "typescript",
            "typebox",
            "pg",
            "named.queries.ts",
            "named_params_ts_pg",
        ),
        (
            "python",
            "pydantic",
            "psycopg",
            "named_queries.py",
            "named_params_py_psycopg",
        ),
        (
            "go",
            "structs",
            "pgx",
            "named.queries.go",
            "named_params_go_pgx",
        ),
        (
            "rust",
            "serde",
            "sqlx",
            "named_queries.rs",
            "named_params_rust_sqlx",
        ),
        (
            "rust",
            "serde",
            "tokio-postgres",
            "named_queries.rs",
            "named_params_rust_tokio_postgres",
        ),
    ] {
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

    // Verify MySQL and SQLite deduplicated repeated named params emit repeated bindings
    let mysql_schema = "CREATE TABLE users (id INT AUTO_INCREMENT PRIMARY KEY, email VARCHAR(255) NOT NULL, is_active TINYINT(1) NOT NULL);";
    let mysql_sql = "-- name: SearchUsers :many\nSELECT id, email FROM users WHERE (sqlc.narg('email') IS NULL OR email = sqlc.narg('email')) AND is_active = @active;";
    let mysql_parser = resolve_parser("mysql").unwrap();
    let (mt, me) = mysql_parser.parse_schema(mysql_schema).unwrap();
    let mq = mysql_parser
        .parse_queries(mysql_sql, &mt, &me, "queries/named.sql")
        .unwrap();
    assert_eq!(mq[0].param_occurrences, vec![1, 1, 2]);
    let mysql_ir = SqlcxIR {
        tables: mt,
        queries: mq,
        enums: me,
    };
    let mysql_go = resolve_language("go", "structs", "database-sql-mysql")
        .unwrap()
        .generate(
            &mysql_ir,
            &TargetConfig {
                language: "go".to_string(),
                out: "./out".to_string(),
                schema: "structs".to_string(),
                driver: "database-sql-mysql".to_string(),
                overrides: std::collections::HashMap::new(),
            },
        )
        .unwrap();
    let mysql_go_q = &mysql_go
        .iter()
        .find(|f| f.path == "named.queries.go")
        .unwrap()
        .content;
    assert!(
        mysql_go_q.contains("email *string, active bool"),
        "{mysql_go_q}"
    );
    assert!(
        mysql_go_q.contains(", email, email, active)"),
        "{mysql_go_q}"
    );
}

#[test]
fn views_and_materialized_views_cross_target_golden_snapshots() {
    let schema = r#"
CREATE TYPE account_tier AS ENUM ('free', 'pro', 'enterprise');

CREATE TABLE orgs (
  id SERIAL PRIMARY KEY,
  slug TEXT NOT NULL UNIQUE,
  tier account_tier NOT NULL
);

CREATE TABLE users (
  id SERIAL PRIMARY KEY,
  org_id INTEGER NOT NULL REFERENCES orgs(id),
  email TEXT NOT NULL UNIQUE,
  bio TEXT
);

CREATE VIEW user_directory (user_id, email, org_id, org_slug, bio_text) AS
SELECT
  u.id,
  u.email,
  u.org_id,
  o.slug,
  COALESCE(u.bio, '')
FROM users u
LEFT JOIN orgs o ON o.id = u.org_id;

CREATE MATERIALIZED VIEW org_member_stats AS
SELECT
  o.id,
  o.slug,
  o.tier,
  COUNT(u.id) AS member_count
FROM orgs o
LEFT JOIN users u ON u.org_id = o.id
GROUP BY o.id, o.slug, o.tier
WITH NO DATA;
"#;

    let queries_sql = r#"
-- name: GetDirectoryUser :one
SELECT * FROM user_directory WHERE user_id = $1;

-- name: ListOrgDirectoryWithStats :many
SELECT d.user_id, d.email, d.bio_text, s.tier, s.member_count
FROM user_directory d
INNER JOIN org_member_stats s ON s.id = d.org_id
WHERE s.member_count >= $1;
"#;

    let parser = resolve_parser("postgres").unwrap();
    let (tables, enums) = parser.parse_schema(schema).unwrap();
    let queries = parser
        .parse_queries(queries_sql, &tables, &enums, "queries/views.sql")
        .unwrap();
    let ir = SqlcxIR {
        tables,
        queries,
        enums,
    };

    for (lang, schema_gen, driver, expected_file, snap_name) in [
        (
            "typescript",
            "typebox",
            "pg",
            "views.queries.ts",
            "views_ts_pg",
        ),
        (
            "python",
            "pydantic",
            "asyncpg",
            "views_queries.py",
            "views_py_asyncpg",
        ),
        (
            "go",
            "structs",
            "database-sql",
            "views.queries.go",
            "views_go_database_sql",
        ),
        (
            "rust",
            "serde",
            "sqlx",
            "views_queries.rs",
            "views_rust_sqlx",
        ),
    ] {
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
fn typed_enums_cross_target_golden_snapshots() {
    let schema = r#"
CREATE TYPE "type" AS ENUM ('in-progress', 'in_progress', '1st', 'done');
CREATE TYPE users AS ENUM ('starter', 'scale');

CREATE TABLE users (
  id SERIAL PRIMARY KEY,
  state "type" NOT NULL,
  plan users NOT NULL,
  -- @enum("owner", "read-only", "read_only")
  role TEXT NOT NULL DEFAULT 'read-only'
);
"#;

    let parser = resolve_parser("postgres").unwrap();
    let (tables, enums) = parser.parse_schema(schema).unwrap();
    let ir = SqlcxIR {
        tables,
        queries: vec![],
        enums,
    };

    for (lang, schema_gen, driver, expected_file, snap_name) in [
        (
            "typescript",
            "typebox",
            "pg",
            "schema.ts",
            "typed_enums_ts_typebox",
        ),
        ("typescript", "zod", "pg", "schema.ts", "typed_enums_ts_zod"),
        (
            "python",
            "pydantic",
            "psycopg",
            "models.py",
            "typed_enums_py_pydantic",
        ),
        (
            "go",
            "structs",
            "pgx",
            "models.go",
            "typed_enums_go_structs",
        ),
        (
            "rust",
            "serde",
            "sqlx",
            "models.rs",
            "typed_enums_rust_serde",
        ),
    ] {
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
            .unwrap_or_else(|| panic!("missing {expected_file} for {lang}/{schema_gen}"));
        insta::assert_snapshot!(snap_name, &file.content);
    }
}

#[test]
fn sql_formatter_golden_snapshot() {
    let raw = r#"
-- Application user queries

--   name:   SearchActiveUsers   :MANY
--   @param   $1   min_created_at
-- Finds active users with optional email filter
select u.id,u.email,o.slug as org_slug,count(p.id) as post_count
from users u
left outer join orgs o on o.id=u.org_id
left join posts p on p.user_id = u.id
where u.created_at between $1 and $2
and (sqlc.narg( 'email' ) is null or u.email = sqlc.narg('email'))
and u.id in (SQLC.SLICE('ids'))
group by u.id,u.email,o.slug
order by u.id desc
limit sqlc.arg('limit')


-- name:  UpsertUser   :ONE
insert into users (name,email,bio) values (@name,@email,sqlc.narg('bio'))
on conflict (email) do update set name=excluded.name, bio=coalesce(sqlc.narg('bio'),users.bio)
returning id, name, email
"#;

    let formatted = format_sql_file(raw);
    assert_eq!(format_sql_file(&formatted), formatted);
    insta::assert_snapshot!("sql_formatter_canonical", formatted);
}

#[test]
fn lineage_graph_golden_snapshots() {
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

CREATE MATERIALIZED VIEW org_stats AS
SELECT o.id, o.slug, COUNT(u.id) AS user_count
FROM orgs o
LEFT JOIN users u ON u.org_id = o.id
GROUP BY o.id, o.slug
WITH NO DATA;
"#;

    let queries = r#"
-- name: ListUserPosts :many
SELECT user_id, email, title FROM user_posts WHERE user_id = $1;

-- name: GetOrgStats :one
SELECT id, slug, user_count FROM org_stats WHERE id = $1;

-- name: CreatePost :one
INSERT INTO posts (author_id, title) VALUES ($1, $2) RETURNING id, title;

-- name: PurgeAuthorPosts :exec
DELETE FROM posts WHERE author_id = $1;
"#;

    let graph = graph_sql(
        "postgres",
        schema,
        &[("queries/blog.sql".to_string(), queries.to_string())],
    )
    .unwrap();
    insta::assert_snapshot!("lineage_graph_human", graph.format_human());
    insta::assert_snapshot!("lineage_graph_mermaid", graph.format_mermaid());
    insta::assert_snapshot!(
        "lineage_graph_json",
        serde_json::to_string_pretty(&graph).unwrap()
    );
}
