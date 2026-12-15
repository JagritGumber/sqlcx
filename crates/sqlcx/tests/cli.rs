use std::process::Command;

fn sqlcx_bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_sqlcx"))
}

#[test]
fn cli_help() {
    let output = sqlcx_bin().arg("--help").output().unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("generate"));
    assert!(stdout.contains("check"));
    assert!(stdout.contains("init"));
    assert!(stdout.contains("schema"));
}

#[test]
fn cli_init_scaffolds_project() {
    let dir = tempfile::tempdir().unwrap();

    let output = sqlcx_bin()
        .arg("init")
        .current_dir(dir.path())
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(dir.path().join("sqlcx.toml").exists());
    assert!(dir.path().join("sql/schema.sql").exists());
    assert!(dir.path().join("sql/queries/users.sql").exists());

    // Verify generate works on the scaffolded project
    let output = sqlcx_bin()
        .arg("generate")
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "generate after init failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(dir.path().join("src/db/schema.ts").exists());
    assert!(dir.path().join("src/db/users.queries.ts").exists());
}

#[test]
fn cli_init_refuses_if_config_exists() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("sqlcx.toml"), "existing").unwrap();

    let output = sqlcx_bin()
        .arg("init")
        .current_dir(dir.path())
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("already exists"));
}

#[test]
fn cli_generate_with_fixtures() {
    let dir = tempfile::tempdir().unwrap();
    let sql_dir = dir.path().join("sql");
    std::fs::create_dir_all(sql_dir.join("queries")).unwrap();

    std::fs::copy(
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/fixtures/schema.sql"
        ),
        sql_dir.join("schema.sql"),
    )
    .unwrap();
    std::fs::copy(
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/fixtures/queries/users.sql"
        ),
        sql_dir.join("queries/users.sql"),
    )
    .unwrap();

    let out_dir = dir.path().join("src/db");

    // TOML literal strings (single quotes) avoid backslash escape processing on Windows paths.
    std::fs::write(
        dir.path().join("sqlcx.toml"),
        format!(
            "sql = '{}'\nparser = \"postgres\"\n\n[[targets]]\nlanguage = \"typescript\"\nout = '{}'\nschema = \"typebox\"\ndriver = \"bun-sql\"\n",
            sql_dir.display(),
            out_dir.display()
        ),
    )
    .unwrap();

    let output = sqlcx_bin()
        .arg("generate")
        .current_dir(dir.path())
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(out_dir.join("schema.ts").exists());
    let query_files: Vec<_> = std::fs::read_dir(&out_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().ends_with(".queries.ts"))
        .collect();
    assert!(!query_files.is_empty());
    assert!(!out_dir.join("client.ts").exists());
}

#[test]
fn cli_check_validates_without_writing() {
    let dir = tempfile::tempdir().unwrap();
    let sql_dir = dir.path().join("sql");
    std::fs::create_dir_all(sql_dir.join("queries")).unwrap();

    std::fs::copy(
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/fixtures/schema.sql"
        ),
        sql_dir.join("schema.sql"),
    )
    .unwrap();
    std::fs::copy(
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/fixtures/queries/users.sql"
        ),
        sql_dir.join("queries/users.sql"),
    )
    .unwrap();

    // TOML literal strings (single quotes) avoid backslash escape processing on Windows paths.
    std::fs::write(
        dir.path().join("sqlcx.toml"),
        format!(
            "sql = '{}'\nparser = \"postgres\"\n\n[[targets]]\nlanguage = \"typescript\"\nout = \"./src/db\"\nschema = \"typebox\"\ndriver = \"bun-sql\"\n",
            sql_dir.display()
        ),
    )
    .unwrap();

    let output = sqlcx_bin()
        .arg("check")
        .current_dir(dir.path())
        .output()
        .unwrap();

    assert!(output.status.success());
    assert!(!dir.path().join("src/db/schema.ts").exists());
}

#[test]
fn cli_check_fails_on_invalid_driver() {
    let dir = tempfile::tempdir().unwrap();
    let sql_dir = dir.path().join("sql");
    std::fs::create_dir_all(&sql_dir).unwrap();

    std::fs::write(
        sql_dir.join("schema.sql"),
        "CREATE TABLE users (id SERIAL PRIMARY KEY, name TEXT NOT NULL);",
    )
    .unwrap();

    std::fs::write(
        dir.path().join("sqlcx.toml"),
        "sql = \"./sql\"\nparser = \"postgres\"\n\n[[targets]]\nlanguage = \"typescript\"\nout = \"./src/db\"\nschema = \"typebox\"\ndriver = \"definitely-not-real\"\n",
    )
    .unwrap();

    let output = sqlcx_bin()
        .arg("check")
        .current_dir(dir.path())
        .output()
        .unwrap();

    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("unknown driver generator"));
}

#[test]
fn cli_schema_emits_json_schema() {
    let output = sqlcx_bin().arg("schema").output().unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("\"$schema\""));
    assert!(stdout.contains("\"SqlcxConfig\""));
}

#[test]
fn cli_generate_with_relative_out_path() {
    let dir = tempfile::tempdir().unwrap();
    let sql_dir = dir.path().join("sql");
    std::fs::create_dir_all(sql_dir.join("queries")).unwrap();

    std::fs::copy(
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/fixtures/schema.sql"
        ),
        sql_dir.join("schema.sql"),
    )
    .unwrap();
    std::fs::copy(
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/fixtures/queries/users.sql"
        ),
        sql_dir.join("queries/users.sql"),
    )
    .unwrap();

    // Use RELATIVE out path -- this is what users actually write in config.
    // TOML literal strings (single quotes) avoid backslash escape processing on Windows paths.
    std::fs::write(
        dir.path().join("sqlcx.toml"),
        format!(
            "sql = '{}'\nparser = \"postgres\"\n\n[[targets]]\nlanguage = \"typescript\"\nout = \"./src/db\"\nschema = \"typebox\"\ndriver = \"bun-sql\"\n",
            sql_dir.display()
        ),
    )
    .unwrap();

    let output = sqlcx_bin()
        .arg("generate")
        .current_dir(dir.path())
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    // Files should be at ./src/db/ relative to cwd, NOT double-nested
    assert!(
        dir.path().join("src/db/schema.ts").exists(),
        "schema.ts not found at src/db/"
    );
    assert!(
        dir.path().join("src/db/users.queries.ts").exists(),
        "users.queries.ts not found at src/db/"
    );
    // Should NOT be double-nested
    assert!(
        !dir.path().join("src/db/src/db/schema.ts").exists(),
        "double-nested path detected!"
    );
}

#[test]
fn cli_generate_prunes_stale_query_files() {
    let dir = tempfile::tempdir().unwrap();
    let sql_dir = dir.path().join("sql");
    let queries_dir = sql_dir.join("queries");
    std::fs::create_dir_all(&queries_dir).unwrap();

    std::fs::copy(
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/fixtures/schema.sql"
        ),
        sql_dir.join("schema.sql"),
    )
    .unwrap();

    std::fs::write(
        queries_dir.join("users.sql"),
        "-- name: GetUser :one\nSELECT * FROM users WHERE id = $1;\n",
    )
    .unwrap();

    std::fs::write(
        dir.path().join("sqlcx.toml"),
        "sql = \"./sql\"\nparser = \"postgres\"\n\n[[targets]]\nlanguage = \"typescript\"\nout = \"./src/db\"\nschema = \"typebox\"\ndriver = \"bun-sql\"\n",
    )
    .unwrap();

    let first = sqlcx_bin()
        .arg("generate")
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(
        first.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&first.stderr)
    );
    assert!(dir.path().join("src/db/users.queries.ts").exists());

    std::fs::remove_file(queries_dir.join("users.sql")).unwrap();

    let second = sqlcx_bin()
        .arg("generate")
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(
        second.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert!(!dir.path().join("src/db/users.queries.ts").exists());
}

#[test]
fn cli_generate_accepts_multi_table_inner_join() {
    // JOIN queries with qualified columns now succeed via the multi-table
    // resolver path. Single-table qualified selects are still rejected —
    // that's a separate effort (PR #32).
    let dir = tempfile::tempdir().unwrap();
    let sql_dir = dir.path().join("sql");
    let queries_dir = sql_dir.join("queries");
    std::fs::create_dir_all(&queries_dir).unwrap();

    std::fs::write(
        sql_dir.join("schema.sql"),
        "CREATE TABLE users (id SERIAL PRIMARY KEY, org_id INTEGER NOT NULL, name TEXT NOT NULL);\nCREATE TABLE orgs (id SERIAL PRIMARY KEY, slug TEXT NOT NULL);\n",
    )
    .unwrap();

    std::fs::write(
        queries_dir.join("users.sql"),
        "-- name: ListUsersWithOrg :many\nSELECT users.id, orgs.slug FROM users JOIN orgs ON orgs.id = users.org_id;\n",
    )
    .unwrap();

    std::fs::write(
        dir.path().join("sqlcx.toml"),
        "sql = \"./sql\"\nparser = \"postgres\"\n\n[[targets]]\nlanguage = \"typescript\"\nout = \"./src/db\"\nschema = \"typebox\"\ndriver = \"bun-sql\"\n",
    )
    .unwrap();

    let output = sqlcx_bin()
        .arg("generate")
        .current_dir(dir.path())
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "expected success, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn cli_generate_keeps_files_from_multiple_targets_in_same_out_dir() {
    let dir = tempfile::tempdir().unwrap();
    let sql_dir = dir.path().join("sql");
    let queries_dir = sql_dir.join("queries");
    std::fs::create_dir_all(&queries_dir).unwrap();

    std::fs::copy(
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/fixtures/schema.sql"
        ),
        sql_dir.join("schema.sql"),
    )
    .unwrap();
    std::fs::copy(
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/fixtures/queries/users.sql"
        ),
        queries_dir.join("users.sql"),
    )
    .unwrap();

    std::fs::write(
        dir.path().join("sqlcx.toml"),
        "sql = \"./sql\"\nparser = \"postgres\"\n\n[[targets]]\nlanguage = \"typescript\"\nout = \"./shared\"\nschema = \"typebox\"\ndriver = \"bun-sql\"\n\n[[targets]]\nlanguage = \"python\"\nout = \"./shared\"\nschema = \"pydantic\"\ndriver = \"psycopg\"\n",
    )
    .unwrap();

    let output = sqlcx_bin()
        .arg("generate")
        .current_dir(dir.path())
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(dir.path().join("shared/schema.ts").exists());
    assert!(dir.path().join("shared/users.queries.ts").exists());
    assert!(!dir.path().join("shared/client.ts").exists());
    assert!(dir.path().join("shared/models.py").exists());
    assert!(dir.path().join("shared/users_queries.py").exists());
    assert!(!dir.path().join("shared/client.py").exists());
}

#[test]
fn cli_version_prints_package_version() {
    let output = sqlcx_bin().arg("--version").output().unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("sqlcx"));
    assert!(stdout.contains(env!("CARGO_PKG_VERSION")));
}

#[test]
fn cli_generate_ignores_migrations_created_by_migrate_new() {
    let dir = tempfile::tempdir().unwrap();

    let init = sqlcx_bin()
        .arg("init")
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(
        init.status.success(),
        "init stderr: {}",
        String::from_utf8_lossy(&init.stderr)
    );

    let mig = sqlcx_bin()
        .args(["migrate", "new", "add_bio_column"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(
        mig.status.success(),
        "migrate new stderr: {}",
        String::from_utf8_lossy(&mig.stderr)
    );

    // Put a CREATE TABLE in the migration file; generate must ignore sql/migrations/.
    let mig_entries: Vec<_> = std::fs::read_dir(dir.path().join("sql/migrations"))
        .unwrap()
        .filter_map(|e| e.ok())
        .collect();
    assert_eq!(mig_entries.len(), 1);
    std::fs::write(
        mig_entries[0].path(),
        "CREATE TABLE migration_only_table (id SERIAL PRIMARY KEY);\n",
    )
    .unwrap();

    let gen_out = sqlcx_bin()
        .arg("generate")
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(
        gen_out.status.success(),
        "generate stderr: {}",
        String::from_utf8_lossy(&gen_out.stderr)
    );

    let schema_ts = std::fs::read_to_string(dir.path().join("src/db/schema.ts")).unwrap();
    assert!(schema_ts.contains("SelectUsers"));
    assert!(
        !schema_ts.contains("MigrationOnlyTable"),
        "migration files must not be parsed as schema files:\n{schema_ts}"
    );
}

#[test]
fn cli_generate_resolves_cross_file_enums_across_schema_files() {
    let dir = tempfile::tempdir().unwrap();
    let sql_dir = dir.path().join("sql");
    std::fs::create_dir_all(sql_dir.join("queries")).unwrap();

    std::fs::write(
        sql_dir.join("01_enums.sql"),
        "CREATE TYPE account_role AS ENUM ('owner', 'member', 'viewer');\n",
    )
    .unwrap();
    std::fs::write(
        sql_dir.join("02_accounts.sql"),
        "CREATE TABLE accounts (id SERIAL PRIMARY KEY, role account_role NOT NULL);\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("sqlcx.toml"),
        "sql = \"./sql\"\nparser = \"postgres\"\n\n[[targets]]\nlanguage = \"typescript\"\nout = \"./src/db\"\nschema = \"typebox\"\ndriver = \"pg\"\n",
    )
    .unwrap();

    let output = sqlcx_bin()
        .arg("generate")
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let schema_ts = std::fs::read_to_string(dir.path().join("src/db/schema.ts")).unwrap();
    assert!(schema_ts.contains("export const AccountRole = Type.Union("));
    assert!(schema_ts.contains("\"role\": AccountRole"));
}

#[test]
fn cli_generate_fails_clearly_when_sql_dir_missing() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("sqlcx.toml"),
        "sql = \"./does_not_exist\"\nparser = \"postgres\"\n\n[[targets]]\nlanguage = \"typescript\"\nout = \"./src/db\"\nschema = \"typebox\"\ndriver = \"pg\"\n",
    )
    .unwrap();

    let output = sqlcx_bin()
        .arg("generate")
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("SQL directory does not exist"),
        "stderr: {stderr}"
    );
}

#[test]
fn cli_generate_handles_glob_metacharacters_in_path() {
    let parent = tempfile::tempdir().unwrap();
    let dir = parent.path().join("proj[1]");
    let sql_dir = dir.join("sql");
    std::fs::create_dir_all(sql_dir.join("queries")).unwrap();

    std::fs::write(
        sql_dir.join("schema.sql"),
        "CREATE TABLE items (id SERIAL PRIMARY KEY, name TEXT NOT NULL);\n",
    )
    .unwrap();
    std::fs::write(
        sql_dir.join("queries/items.sql"),
        "-- name: ListItems :many\nSELECT id, name FROM items;\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("sqlcx.toml"),
        "sql = \"./sql\"\nparser = \"postgres\"\n\n[[targets]]\nlanguage = \"typescript\"\nout = \"./src/db\"\nschema = \"typebox\"\ndriver = \"pg\"\n",
    )
    .unwrap();

    let output = sqlcx_bin()
        .arg("generate")
        .current_dir(&dir)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(dir.join("src/db/schema.ts").exists());
    assert!(dir.join("src/db/items.queries.ts").exists());
}

#[test]
fn cli_generate_rejects_duplicate_output_file_across_targets() {
    let dir = tempfile::tempdir().unwrap();
    let sql_dir = dir.path().join("sql");
    std::fs::create_dir_all(&sql_dir).unwrap();
    std::fs::write(
        sql_dir.join("schema.sql"),
        "CREATE TABLE users (id SERIAL PRIMARY KEY);\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("sqlcx.toml"),
        "sql = \"./sql\"\nparser = \"postgres\"\n\n[[targets]]\nlanguage = \"typescript\"\nout = \"./shared\"\nschema = \"typebox\"\ndriver = \"pg\"\n\n[[targets]]\nlanguage = \"typescript\"\nout = \"./shared\"\nschema = \"zod\"\ndriver = \"pg\"\n",
    )
    .unwrap();

    let output = sqlcx_bin()
        .arg("generate")
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("multiple targets emit the same output file"),
        "stderr: {stderr}"
    );
}

#[test]
fn cli_check_reports_unknown_parser_and_invalid_toml() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("sql")).unwrap();
    std::fs::write(
        dir.path().join("sql/schema.sql"),
        "CREATE TABLE users (id SERIAL PRIMARY KEY);\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("sqlcx.toml"),
        "sql = \"./sql\"\nparser = \"oracle\"\n\n[[targets]]\nlanguage = \"typescript\"\nout = \"./src/db\"\nschema = \"typebox\"\ndriver = \"pg\"\n",
    )
    .unwrap();

    let out = sqlcx_bin()
        .arg("check")
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("unknown parser"));

    std::fs::write(dir.path().join("sqlcx.toml"), "this is = [not valid toml").unwrap();
    let out = sqlcx_bin()
        .arg("check")
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("TOML parse error"));
}

#[test]
fn cli_generate_uses_cache_and_invalidates_on_sql_change() {
    let dir = tempfile::tempdir().unwrap();
    let sql_dir = dir.path().join("sql");
    std::fs::create_dir_all(&sql_dir).unwrap();
    std::fs::write(
        sql_dir.join("schema.sql"),
        "CREATE TABLE users (id SERIAL PRIMARY KEY, name TEXT NOT NULL);\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("sqlcx.toml"),
        "sql = \"./sql\"\nparser = \"postgres\"\n\n[[targets]]\nlanguage = \"typescript\"\nout = \"./src/db\"\nschema = \"typebox\"\ndriver = \"pg\"\n",
    )
    .unwrap();

    let first = sqlcx_bin()
        .arg("generate")
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(first.status.success());
    assert!(String::from_utf8_lossy(&first.stderr).contains("Cache miss"));

    let second = sqlcx_bin()
        .arg("generate")
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(second.status.success());
    assert!(String::from_utf8_lossy(&second.stderr).contains("Cache hit"));

    std::fs::write(
        sql_dir.join("schema.sql"),
        "CREATE TABLE users (id SERIAL PRIMARY KEY, name TEXT NOT NULL, email TEXT NOT NULL);\n",
    )
    .unwrap();
    let third = sqlcx_bin()
        .arg("generate")
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(third.status.success());
    assert!(String::from_utf8_lossy(&third.stderr).contains("Cache miss"));
    let schema_ts = std::fs::read_to_string(dir.path().join("src/db/schema.ts")).unwrap();
    assert!(schema_ts.contains("\"email\""));
}

#[test]
fn cli_migrate_status_errors_when_database_url_empty() {
    let dir = tempfile::tempdir().unwrap();
    let init = sqlcx_bin()
        .arg("init")
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(init.status.success());

    let output = sqlcx_bin()
        .args(["migrate", "status"])
        .env("SQLCX_DATABASE_URL", "   ")
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("SQLCX_DATABASE_URL"), "stderr: {stderr}");
}

#[test]
fn cli_generate_manifest_ignores_path_traversal_entries() {
    let dir = tempfile::tempdir().unwrap();
    let sql_dir = dir.path().join("sql");
    let out_dir = dir.path().join("src/db");
    std::fs::create_dir_all(&sql_dir).unwrap();
    std::fs::create_dir_all(&out_dir).unwrap();

    // Create a canary file outside out_dir and a poisoned manifest pointing to it.
    let canary = dir.path().join("src/canary.txt");
    std::fs::write(&canary, "do not delete").unwrap();
    std::fs::write(
        out_dir.join(".sqlcx-manifest.json"),
        r#"{"files": ["../canary.txt"]}"#,
    )
    .unwrap();

    std::fs::write(
        sql_dir.join("schema.sql"),
        "CREATE TABLE users (id SERIAL PRIMARY KEY);\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("sqlcx.toml"),
        "sql = \"./sql\"\nparser = \"postgres\"\n\n[[targets]]\nlanguage = \"typescript\"\nout = \"./src/db\"\nschema = \"typebox\"\ndriver = \"pg\"\n",
    )
    .unwrap();

    let output = sqlcx_bin()
        .arg("generate")
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(
        canary.exists(),
        "path traversal in manifest must never delete files outside out_dir"
    );
}
