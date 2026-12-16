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
    assert!(stdout.contains("inspect"));
    assert!(stdout.contains("diff"));
    assert!(stdout.contains("lint"));
    assert!(stdout.contains("stats"));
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

#[test]
fn cli_generate_dry_run_validates_without_writing_outputs_or_cache() {
    let dir = tempfile::tempdir().unwrap();
    let sql_dir = dir.path().join("sql");
    std::fs::create_dir_all(sql_dir.join("queries")).unwrap();

    std::fs::write(
        sql_dir.join("schema.sql"),
        "CREATE TABLE users (id SERIAL PRIMARY KEY, name TEXT NOT NULL, email TEXT NOT NULL UNIQUE);\n",
    )
    .unwrap();
    std::fs::write(
        sql_dir.join("queries/users.sql"),
        "-- name: GetUser :one\nSELECT u.id, u.email FROM users u WHERE u.id = $1;\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("sqlcx.toml"),
        "sql = \"./sql\"\nparser = \"postgres\"\n\n[[targets]]\nlanguage = \"typescript\"\nout = \"./src/db\"\nschema = \"typebox\"\ndriver = \"pg\"\n",
    )
    .unwrap();

    let output = sqlcx_bin()
        .args(["generate", "--dry-run"])
        .current_dir(dir.path())
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("Dry run: would write"), "stderr: {stderr}");
    assert!(stderr.contains("schema.ts"), "stderr: {stderr}");
    assert!(stderr.contains("users.queries.ts"), "stderr: {stderr}");
    assert!(stderr.contains("no files written"), "stderr: {stderr}");
    assert!(!dir.path().join("src/db").exists());
    assert!(!dir.path().join(".sqlcx").exists());
}

#[test]
fn cli_check_does_not_write_cache_or_generated_files() {
    let dir = tempfile::tempdir().unwrap();
    let sql_dir = dir.path().join("sql");
    std::fs::create_dir_all(sql_dir.join("queries")).unwrap();
    std::fs::write(
        sql_dir.join("schema.sql"),
        "CREATE TABLE items (id SERIAL PRIMARY KEY, title TEXT NOT NULL);\n",
    )
    .unwrap();
    std::fs::write(
        sql_dir.join("queries/items.sql"),
        "-- name: ListItems :many\nSELECT id, title FROM items;\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("sqlcx.toml"),
        "sql = \"./sql\"\nparser = \"postgres\"\n\n[[targets]]\nlanguage = \"rust\"\nout = \"./src/db\"\nschema = \"serde\"\ndriver = \"sqlx\"\n",
    )
    .unwrap();

    let output = sqlcx_bin()
        .arg("check")
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("Check passed:"), "stderr: {stderr}");
    assert!(stderr.contains("files validated"), "stderr: {stderr}");
    assert!(!dir.path().join("src/db").exists());
    assert!(!dir.path().join(".sqlcx").exists());
}

#[test]
fn cli_check_and_dry_run_detect_duplicate_query_names() {
    let dir = tempfile::tempdir().unwrap();
    let sql_dir = dir.path().join("sql");
    std::fs::create_dir_all(sql_dir.join("queries")).unwrap();
    std::fs::write(
        sql_dir.join("schema.sql"),
        "CREATE TABLE users (id SERIAL PRIMARY KEY, email TEXT NOT NULL);\n",
    )
    .unwrap();
    std::fs::write(
        sql_dir.join("queries/a.sql"),
        "-- name: GetUser :one\nSELECT id FROM users WHERE id = $1;\n",
    )
    .unwrap();
    std::fs::write(
        sql_dir.join("queries/b.sql"),
        "-- name: get_user :one\nSELECT email FROM users WHERE id = $1;\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("sqlcx.toml"),
        "sql = \"./sql\"\nparser = \"postgres\"\n\n[[targets]]\nlanguage = \"go\"\nout = \"./db\"\nschema = \"structs\"\ndriver = \"pgx\"\n",
    )
    .unwrap();

    for args in [vec!["check"], vec!["generate", "--dry-run"]] {
        let out = sqlcx_bin()
            .args(&args)
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert!(!out.status.success(), "args={args:?} should fail");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("duplicate query name"),
            "args={args:?}, stderr: {stderr}"
        );
    }
    assert!(!dir.path().join("db").exists());
    assert!(!dir.path().join(".sqlcx").exists());
}

#[test]
fn cli_check_and_dry_run_detect_target_output_conflicts_across_equivalent_paths() {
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
        "sql = \"./sql\"\nparser = \"postgres\"\n\n[[targets]]\nlanguage = \"typescript\"\nout = \"./shared\"\nschema = \"typebox\"\ndriver = \"pg\"\n\n[[targets]]\nlanguage = \"typescript\"\nout = \"shared\"\nschema = \"zod\"\ndriver = \"pg\"\n",
    )
    .unwrap();

    for args in [vec!["check"], vec!["generate", "--dry-run"]] {
        let out = sqlcx_bin()
            .args(&args)
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert!(!out.status.success(), "args={args:?} should fail");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("multiple targets emit the same output file"),
            "args={args:?}, stderr: {stderr}"
        );
    }
    assert!(!dir.path().join("shared").exists());
}

#[test]
fn cli_check_rejects_empty_targets_and_empty_sql_dir() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("sql")).unwrap();

    std::fs::write(
        dir.path().join("sqlcx.toml"),
        "sql = \"./sql\"\nparser = \"postgres\"\ntargets = []\n",
    )
    .unwrap();
    let out = sqlcx_bin()
        .arg("check")
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("no targets configured"));

    std::fs::write(
        dir.path().join("sqlcx.toml"),
        "sql = \"./sql\"\nparser = \"postgres\"\n\n[[targets]]\nlanguage = \"typescript\"\nout = \"./src/db\"\nschema = \"typebox\"\ndriver = \"pg\"\n",
    )
    .unwrap();
    let out = sqlcx_bin()
        .arg("check")
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("no .sql files found"));
}

#[test]
fn cli_check_rejects_unannotated_query_file_and_duplicate_tables() {
    let dir = tempfile::tempdir().unwrap();
    let sql_dir = dir.path().join("sql");
    std::fs::create_dir_all(sql_dir.join("queries")).unwrap();
    std::fs::write(
        sql_dir.join("schema.sql"),
        "CREATE TABLE users (id SERIAL PRIMARY KEY);\n",
    )
    .unwrap();
    std::fs::write(
        sql_dir.join("queries/orphan.sql"),
        "SELECT id FROM users;\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("sqlcx.toml"),
        "sql = \"./sql\"\nparser = \"postgres\"\n\n[[targets]]\nlanguage = \"typescript\"\nout = \"./src/db\"\nschema = \"typebox\"\ndriver = \"pg\"\n",
    )
    .unwrap();

    let out = sqlcx_bin()
        .arg("check")
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("missing query annotation"));

    std::fs::remove_file(sql_dir.join("queries/orphan.sql")).unwrap();
    std::fs::write(
        sql_dir.join("02_dup.sql"),
        "CREATE TABLE users (id SERIAL PRIMARY KEY);\n",
    )
    .unwrap();
    let out = sqlcx_bin()
        .arg("check")
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("duplicate table definition"));
}

#[test]
fn cli_inspect_json_outputs_tables_enums_queries_and_targets_offline() {
    let dir = tempfile::tempdir().unwrap();
    let sql_dir = dir.path().join("sql");
    std::fs::create_dir_all(sql_dir.join("queries")).unwrap();

    std::fs::write(
        sql_dir.join("schema.sql"),
        r#"CREATE TYPE account_tier AS ENUM ('free', 'pro', 'enterprise');

CREATE TABLE orgs (
  id SERIAL PRIMARY KEY,
  slug TEXT NOT NULL UNIQUE,
  tier account_tier NOT NULL DEFAULT 'free'
);

CREATE TABLE users (
  id SERIAL PRIMARY KEY,
  org_id INTEGER NOT NULL REFERENCES orgs(id),
  name TEXT NOT NULL,
  bio TEXT
);
"#,
    )
    .unwrap();

    std::fs::write(
        sql_dir.join("queries/reports.sql"),
        r#"-- name: OrgUserStats :many
SELECT
  o.id,
  COALESCE(o.slug, 'none') AS org_slug,
  COUNT(u.id) AS member_count,
  CAST(o.tier AS TEXT) AS tier_label
FROM orgs o
LEFT JOIN users u ON u.org_id = o.id
GROUP BY o.id, o.slug, o.tier;

-- name: DirectoryNames :many
SELECT id, name AS label FROM users WHERE name = $1
UNION ALL
SELECT id, slug FROM orgs WHERE slug = $2;
"#,
    )
    .unwrap();

    std::fs::write(
        dir.path().join("sqlcx.toml"),
        r#"sql = "./sql"
parser = "postgres"

[overrides]
uuid = "string"

[[targets]]
language = "typescript"
out = "./src/ts_db"
schema = "typebox"
driver = "pg"

[[targets]]
language = "rust"
out = "./src/rs_db"
schema = "serde"
driver = "sqlx"
[targets.overrides]
uuid = "uuid::Uuid"
"#,
    )
    .unwrap();

    let out1 = sqlcx_bin()
        .args(["inspect", "--json"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(
        out1.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out1.stderr)
    );
    assert!(
        out1.stderr.is_empty(),
        "inspect --json should keep stderr clean on success, got: {}",
        String::from_utf8_lossy(&out1.stderr)
    );

    // Must not write cache or generated directories
    assert!(!dir.path().join(".sqlcx").exists());
    assert!(!dir.path().join("src/ts_db").exists());
    assert!(!dir.path().join("src/rs_db").exists());

    let stdout1 = String::from_utf8(out1.stdout).unwrap();
    let report: serde_json::Value = serde_json::from_str(&stdout1).unwrap();

    assert_eq!(report["parser"], "postgres");
    assert_eq!(report["sqlDir"], "./sql");
    assert_eq!(report["summary"]["tableCount"], 2);
    assert_eq!(report["summary"]["enumCount"], 1);
    assert_eq!(report["summary"]["queryCount"], 2);
    assert_eq!(report["summary"]["targetCount"], 2);
    assert!(
        report["summary"]["generatedFileCount"]
            .as_u64()
            .unwrap_or(0)
            >= 5
    );

    assert_eq!(report["enums"][0]["name"], "account_tier");
    assert_eq!(report["tables"].as_array().unwrap().len(), 2);

    let queries = report["queries"].as_array().unwrap();
    assert_eq!(queries.len(), 2);
    assert_eq!(queries[0]["name"], "OrgUserStats");
    assert_eq!(queries[0]["command"], "many");
    assert_eq!(queries[0]["sourceFile"], "sql/queries/reports.sql");
    assert_eq!(queries[0]["returns"][1]["alias"], "org_slug");
    assert_eq!(queries[0]["returns"][1]["nullable"], false);
    assert_eq!(queries[0]["returns"][2]["alias"], "member_count");
    assert_eq!(queries[0]["returns"][2]["type"]["normalized"], "bigint");
    assert_eq!(queries[0]["returns"][2]["nullable"], false);

    assert_eq!(queries[1]["name"], "DirectoryNames");
    assert_eq!(queries[1]["params"].as_array().unwrap().len(), 2);
    assert_eq!(queries[1]["params"][0]["name"], "name");
    assert_eq!(queries[1]["params"][1]["name"], "slug");

    let targets = report["targets"].as_array().unwrap();
    assert_eq!(targets.len(), 2);
    assert_eq!(targets[0]["language"], "typescript");
    assert_eq!(targets[0]["overrides"]["uuid"], "string");
    assert!(
        targets[0]["files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f == "reports.queries.ts")
    );
    assert_eq!(targets[1]["language"], "rust");
    assert_eq!(targets[1]["overrides"]["uuid"], "uuid::Uuid");
    assert!(
        targets[1]["files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f == "reports_queries.rs")
    );

    // Deterministic output across repeated runs
    let out2 = sqlcx_bin()
        .args(["inspect", "--json"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(out2.status.success());
    assert_eq!(stdout1, String::from_utf8(out2.stdout).unwrap());
}

#[test]
fn cli_inspect_human_outputs_readable_summary_offline() {
    let dir = tempfile::tempdir().unwrap();
    let sql_dir = dir.path().join("sql");
    std::fs::create_dir_all(sql_dir.join("queries")).unwrap();
    std::fs::write(
        sql_dir.join("schema.sql"),
        "CREATE TABLE items (id SERIAL PRIMARY KEY, title TEXT NOT NULL);\n",
    )
    .unwrap();
    std::fs::write(
        sql_dir.join("queries/items.sql"),
        "-- name: CountItems :one\nSELECT COUNT(*) AS total FROM items;\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("sqlcx.toml"),
        "sql = \"./sql\"\nparser = \"postgres\"\n\n[[targets]]\nlanguage = \"go\"\nout = \"./db\"\nschema = \"structs\"\ndriver = \"pgx\"\n",
    )
    .unwrap();

    let out = sqlcx_bin()
        .arg("inspect")
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("Parser: postgres"), "stdout: {stdout}");
    assert!(stdout.contains("Tables:"), "stdout: {stdout}");
    assert!(stdout.contains("CountItems :one"), "stdout: {stdout}");
    assert!(stdout.contains("total:bigint"), "stdout: {stdout}");
    assert!(stdout.contains("Targets:"), "stdout: {stdout}");
    assert!(!dir.path().join("db").exists());
    assert!(!dir.path().join(".sqlcx").exists());
}

#[test]
fn cli_inspect_json_fails_cleanly_on_query_diagnostics() {
    let dir = tempfile::tempdir().unwrap();
    let sql_dir = dir.path().join("sql");
    std::fs::create_dir_all(sql_dir.join("queries")).unwrap();
    std::fs::write(
        sql_dir.join("schema.sql"),
        "CREATE TABLE users (id SERIAL PRIMARY KEY, name TEXT NOT NULL);\n",
    )
    .unwrap();
    std::fs::write(
        sql_dir.join("queries/broken.sql"),
        "-- name: BrokenGap :one\nSELECT id FROM users WHERE id = $1 AND name = $3;\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("sqlcx.toml"),
        "sql = \"./sql\"\nparser = \"postgres\"\n\n[[targets]]\nlanguage = \"typescript\"\nout = \"./src/db\"\nschema = \"typebox\"\ndriver = \"pg\"\n",
    )
    .unwrap();

    let out = sqlcx_bin()
        .args(["inspect", "--json"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(
        out.stdout.is_empty(),
        "failed inspect --json must not emit partial stdout"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("[parameter_gap]"), "stderr: {stderr}");
    assert!(stderr.contains("missing $2"), "stderr: {stderr}");
    assert!(!dir.path().join(".sqlcx").exists());
    assert!(!dir.path().join("src/db").exists());
}

#[test]
fn cli_diff_human_and_json_report_schema_changes_offline() {
    let dir = tempfile::tempdir().unwrap();
    let old_path = dir.path().join("v1.sql");
    let new_path = dir.path().join("v2.sql");

    std::fs::write(
        &old_path,
        r#"
CREATE TYPE user_status AS ENUM ('active', 'inactive');

CREATE TABLE users (
  id SERIAL PRIMARY KEY,
  email TEXT NOT NULL,
  bio TEXT,
  legacy_flag BOOLEAN
);

CREATE TABLE old_audit (
  id SERIAL PRIMARY KEY,
  detail TEXT NOT NULL
);
"#,
    )
    .unwrap();

    std::fs::write(
        &new_path,
        r#"
CREATE TYPE user_status AS ENUM ('active', 'inactive', 'suspended');
CREATE TYPE plan_tier AS ENUM ('free', 'pro');

CREATE TABLE users (
  id SERIAL PRIMARY KEY,
  email TEXT,
  bio TEXT NOT NULL,
  tier plan_tier NOT NULL DEFAULT 'free'
);

CREATE TABLE orgs (
  id SERIAL PRIMARY KEY,
  slug TEXT NOT NULL UNIQUE
);
"#,
    )
    .unwrap();

    // Human-readable output
    let human = sqlcx_bin()
        .args(["diff", "v1.sql", "v2.sql"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(
        human.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&human.stderr)
    );
    let human_stdout = String::from_utf8_lossy(&human.stdout);
    assert!(human_stdout.contains("Dialect: postgres"), "{human_stdout}");
    assert!(
        human_stdout.contains("+1 -1 ~1 tables, +1 -0 ~1 enums"),
        "{human_stdout}"
    );
    assert!(human_stdout.contains("[DESTRUCTIVE]"), "{human_stdout}");
    assert!(human_stdout.contains("CREATE TABLE orgs"), "{human_stdout}");
    assert!(
        human_stdout.contains("ALTER TABLE users ALTER COLUMN bio SET NOT NULL;"),
        "{human_stdout}"
    );
    assert!(
        human_stdout.contains("DROP TABLE old_audit;"),
        "{human_stdout}"
    );

    // JSON output (deterministic across repeated runs)
    let json1 = sqlcx_bin()
        .args(["diff", "v1.sql", "v2.sql", "--json"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(
        json1.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&json1.stderr)
    );
    let json_text = String::from_utf8(json1.stdout).unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&json_text).unwrap();
    assert_eq!(parsed["dialect"], "postgres");
    assert_eq!(parsed["hasChanges"], true);
    assert_eq!(parsed["summary"]["addedTables"], 1);
    assert_eq!(parsed["summary"]["droppedTables"], 1);
    assert_eq!(parsed["summary"]["alteredTables"], 1);
    assert_eq!(parsed["summary"]["addedEnums"], 1);
    assert_eq!(parsed["summary"]["alteredEnums"], 1);
    assert_eq!(parsed["summary"]["hasDestructiveChanges"], true);
    assert_eq!(parsed["tables"]["added"][0]["name"], "orgs");
    assert_eq!(parsed["tables"]["dropped"][0], "old_audit");
    assert_eq!(parsed["enums"]["altered"][0]["addedValues"][0], "suspended");
    assert!(
        !parsed["migrationPlan"]["statements"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    let json2 = sqlcx_bin()
        .args(["diff", "v1.sql", "v2.sql", "--json"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(json2.status.success());
    assert_eq!(json_text, String::from_utf8(json2.stdout).unwrap());

    // SQL-only output
    let sql_out = sqlcx_bin()
        .args(["diff", "v1.sql", "v2.sql", "--sql"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(sql_out.status.success());
    let sql_text = String::from_utf8_lossy(&sql_out.stdout);
    assert!(
        sql_text.contains("ALTER TYPE user_status ADD VALUE 'suspended';"),
        "{sql_text}"
    );
    assert!(sql_text.contains("DROP TABLE old_audit;"), "{sql_text}");

    // Offline guarantee: zero disk writes
    assert!(!dir.path().join(".sqlcx").exists());
}

#[test]
fn cli_diff_supports_directories_dialects_and_identical_schemas() {
    let dir = tempfile::tempdir().unwrap();
    let v1_dir = dir.path().join("schema_v1");
    let v2_dir = dir.path().join("schema_v2");
    std::fs::create_dir_all(v1_dir.join("queries")).unwrap();
    std::fs::create_dir_all(v2_dir.join("queries")).unwrap();

    std::fs::write(
        v1_dir.join("01_items.sql"),
        "CREATE TABLE items (id INT AUTO_INCREMENT PRIMARY KEY, label VARCHAR(64) NOT NULL);\n",
    )
    .unwrap();
    std::fs::write(
        v1_dir.join("queries/items.sql"),
        "-- name: ListItems :many\nSELECT id, label FROM items;\n",
    )
    .unwrap();

    std::fs::write(
        v2_dir.join("01_items.sql"),
        "CREATE TABLE items (id INT AUTO_INCREMENT PRIMARY KEY, label TEXT NULL, active TINYINT(1) NOT NULL);\n",
    )
    .unwrap();

    let out = sqlcx_bin()
        .args([
            "diff",
            "schema_v1",
            "schema_v2",
            "--parser",
            "mysql",
            "--json",
        ])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(parsed["dialect"], "mysql");
    assert_eq!(parsed["hasChanges"], true);
    assert_eq!(
        parsed["tables"]["altered"][0]["addedColumns"][0]["name"],
        "active"
    );

    // Identical schema comparison
    let same = sqlcx_bin()
        .args(["diff", "schema_v1", "schema_v1", "--parser", "mysql"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(same.status.success());
    assert!(
        String::from_utf8_lossy(&same.stdout).contains("No schema differences detected."),
        "{}",
        String::from_utf8_lossy(&same.stdout)
    );
}

#[test]
fn cli_diff_errors_cleanly_on_missing_path_or_unknown_parser() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("a.sql"),
        "CREATE TABLE t (id SERIAL PRIMARY KEY);",
    )
    .unwrap();

    let missing = sqlcx_bin()
        .args(["diff", "a.sql", "missing.sql", "--json"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(!missing.status.success());
    assert!(missing.stdout.is_empty());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("schema path does not exist"));

    let bad_parser = sqlcx_bin()
        .args(["diff", "a.sql", "a.sql", "--parser", "oracle"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(!bad_parser.status.success());
    assert!(String::from_utf8_lossy(&bad_parser.stderr).contains("unknown parser"));
}

#[test]
fn cli_diff_check_destructive_passes_safe_and_fails_breaking_migrations() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("v1.sql"),
        r#"
CREATE TABLE users (
  id SERIAL PRIMARY KEY,
  email VARCHAR(255) NOT NULL,
  score BIGINT NOT NULL,
  legacy_col TEXT
);
CREATE TABLE old_logs (
  id SERIAL PRIMARY KEY
);
"#,
    )
    .unwrap();

    // Safe additive + widening change
    std::fs::write(
        dir.path().join("v2_safe.sql"),
        r#"
CREATE TABLE users (
  id SERIAL PRIMARY KEY,
  email TEXT NOT NULL,
  score BIGINT NOT NULL,
  legacy_col TEXT,
  nickname TEXT,
  verified BOOLEAN NOT NULL DEFAULT FALSE
);
CREATE TABLE old_logs (
  id SERIAL PRIMARY KEY
);
CREATE TABLE projects (
  id SERIAL PRIMARY KEY,
  name TEXT NOT NULL
);
"#,
    )
    .unwrap();

    // Destructive changes: DROP TABLE, DROP COLUMN, type narrowing, NOT NULL without default
    std::fs::write(
        dir.path().join("v2_breaking.sql"),
        r#"
CREATE TABLE users (
  id SERIAL PRIMARY KEY,
  email VARCHAR(64) NOT NULL,
  score INTEGER NOT NULL,
  org_id INTEGER NOT NULL
);
"#,
    )
    .unwrap();

    let safe_out = sqlcx_bin()
        .args([
            "diff",
            "v1.sql",
            "v2_safe.sql",
            "--parser",
            "postgres",
            "--check-destructive",
        ])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(
        safe_out.status.success(),
        "expected safe diff to pass, stderr: {}",
        String::from_utf8_lossy(&safe_out.stderr)
    );

    let breaking_out = sqlcx_bin()
        .args([
            "diff",
            "v1.sql",
            "v2_breaking.sql",
            "--parser",
            "postgres",
            "--json",
            "--check-destructive",
        ])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(
        !breaking_out.status.success(),
        "expected breaking diff to fail with --check-destructive"
    );
    // Stdout remains valid JSON
    let json_val: serde_json::Value = serde_json::from_slice(&breaking_out.stdout).unwrap();
    assert_eq!(json_val["hasChanges"], true);
    let stderr = String::from_utf8_lossy(&breaking_out.stderr);
    assert!(stderr.contains("[drop_table]"), "{stderr}");
    assert!(stderr.contains("[drop_column]"), "{stderr}");
    assert!(stderr.contains("[type_narrowing]"), "{stderr}");
    assert!(stderr.contains("[not_null_without_default]"), "{stderr}");
}

#[test]
fn cli_lint_human_json_and_strict_exit_codes() {
    let dir = tempfile::tempdir().unwrap();
    let sql_dir = dir.path().join("sql");
    std::fs::create_dir_all(sql_dir.join("queries")).unwrap();
    std::fs::write(
        dir.path().join("sqlcx.toml"),
        "sql = './sql'\nparser = \"postgres\"\n\n[[targets]]\nlanguage = \"typescript\"\nout = './src/db'\nschema = \"typebox\"\ndriver = \"pg\"\n",
    )
    .unwrap();
    std::fs::write(
        sql_dir.join("schema.sql"),
        r#"
CREATE TABLE users (
  id SERIAL PRIMARY KEY,
  name TEXT NOT NULL,
  email TEXT NOT NULL UNIQUE
);
"#,
    )
    .unwrap();
    std::fs::write(
        sql_dir.join("queries/users.sql"),
        r#"
-- name: GetUser :one
SELECT id, name, email FROM users WHERE id = $1;
"#,
    )
    .unwrap();

    // 1. Clean project passes --strict and writes zero disk outputs
    let clean = sqlcx_bin()
        .args(["lint", "--strict"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(
        clean.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&clean.stderr)
    );
    assert!(String::from_utf8_lossy(&clean.stdout).contains("No lint issues found."));
    assert!(!dir.path().join(".sqlcx").exists());
    assert!(!dir.path().join("src/db").exists());

    // 2. Warnings only (unused table + unused column): default exits 0, --strict exits 1
    std::fs::write(
        sql_dir.join("schema.sql"),
        r#"
CREATE TABLE users (
  id SERIAL PRIMARY KEY,
  name TEXT NOT NULL,
  email TEXT NOT NULL UNIQUE,
  bio TEXT
);
CREATE TABLE unused_logs (
  id SERIAL PRIMARY KEY,
  msg TEXT NOT NULL
);
"#,
    )
    .unwrap();

    let warn_default = sqlcx_bin()
        .arg("lint")
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(warn_default.status.success());
    let warn_stdout = String::from_utf8_lossy(&warn_default.stdout);
    assert!(warn_stdout.contains("unused_table"), "{warn_stdout}");
    assert!(warn_stdout.contains("unused_column"), "{warn_stdout}");

    let warn_strict = sqlcx_bin()
        .args(["lint", "--json", "--strict"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(!warn_strict.status.success());
    let warn_json: serde_json::Value = serde_json::from_slice(&warn_strict.stdout).unwrap();
    assert_eq!(warn_json["summary"]["errors"], 0);
    assert_eq!(warn_json["summary"]["warnings"], 2);

    // 3. Errors (missing WHERE + SELECT * across JOIN): fails even without --strict
    std::fs::write(
        sql_dir.join("queries/users.sql"),
        r#"
-- name: WipeUsers :exec
DELETE FROM users;

-- name: BadJoin :many
SELECT * FROM users u INNER JOIN unused_logs l ON u.id = l.id;
"#,
    )
    .unwrap();

    let err_out = sqlcx_bin()
        .args(["lint", "--json"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(!err_out.status.success());
    let err_json: serde_json::Value = serde_json::from_slice(&err_out.stdout).unwrap();
    assert_eq!(err_json["summary"]["errors"], 2);
    let rules: Vec<&str> = err_json["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|f| f["rule"].as_str())
        .collect();
    assert!(rules.contains(&"missing_where_clause"), "{rules:?}");
    assert!(rules.contains(&"select_star_join"), "{rules:?}");
}

#[test]
fn cli_stats_human_json_and_strict_exit_codes() {
    let dir = tempfile::tempdir().unwrap();
    let sql_dir = dir.path().join("sql");
    std::fs::create_dir_all(sql_dir.join("queries")).unwrap();
    std::fs::write(
        dir.path().join("sqlcx.toml"),
        r#"sql = './sql'
parser = "postgres"

[[targets]]
language = "typescript"
out = './src/db'
schema = "typebox"
driver = "pg"

[[targets]]
language = "rust"
out = './rs/db'
schema = "serde"
driver = "sqlx"
"#,
    )
    .unwrap();
    std::fs::write(
        sql_dir.join("schema.sql"),
        r#"
CREATE TYPE status_kind AS ENUM ('active', 'archived');
CREATE TABLE users (
  id SERIAL PRIMARY KEY,
  name TEXT NOT NULL,
  bio TEXT,
  status status_kind NOT NULL DEFAULT 'active'
);
"#,
    )
    .unwrap();
    std::fs::write(
        sql_dir.join("queries/users.sql"),
        r#"
-- name: GetUser :one
SELECT id, name, bio, status FROM users WHERE id = $1;

-- name: ListUsersByIds :many
SELECT id, name FROM users WHERE id IN (sqlc.slice('ids'));

-- name: UpsertUser :exec
INSERT INTO users (name, bio, status) VALUES ($1, $2, $3)
ON CONFLICT (id) DO UPDATE SET name = EXCLUDED.name;
"#,
    )
    .unwrap();

    // Clean project: stats --strict passes and writes zero files
    let strict_ok = sqlcx_bin()
        .args(["stats", "--strict"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(
        strict_ok.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&strict_ok.stderr)
    );
    let human = String::from_utf8_lossy(&strict_ok.stdout);
    assert!(
        human.contains("Schema: 1 table(s), 4 column(s) (1 nullable), 1 enum(s)"),
        "{human}"
    );
    assert!(
        human.contains("Queries: 3 total across 1 file(s)"),
        "{human}"
    );
    assert!(human.contains("1 slice"), "{human}");
    assert!(!dir.path().join(".sqlcx").exists());
    assert!(!dir.path().join("src/db").exists());

    // Structured JSON report
    let json_out = sqlcx_bin()
        .args(["stats", "--json"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(json_out.status.success());
    let v: serde_json::Value = serde_json::from_slice(&json_out.stdout).unwrap();
    assert_eq!(v["summary"]["tableCount"], 1);
    assert_eq!(v["summary"]["columnCount"], 4);
    assert_eq!(v["summary"]["nullableColumnCount"], 1);
    assert_eq!(v["summary"]["enumCount"], 1);
    assert_eq!(v["summary"]["queryCount"], 3);
    assert_eq!(v["summary"]["sliceParamCount"], 1);
    assert_eq!(v["summary"]["targetCount"], 2);
    assert_eq!(v["commands"]["one"], 1);
    assert_eq!(v["commands"]["many"], 1);
    assert_eq!(v["commands"]["exec"], 1);
    assert_eq!(v["summary"]["unusedTableCount"], 0);
    assert_eq!(v["summary"]["unusedColumnCount"], 0);

    // Add an unused table -> default stats exits 0, --strict exits 1
    std::fs::write(
        sql_dir.join("schema.sql"),
        r#"
CREATE TYPE status_kind AS ENUM ('active', 'archived');
CREATE TABLE users (
  id SERIAL PRIMARY KEY,
  name TEXT NOT NULL,
  bio TEXT,
  status status_kind NOT NULL DEFAULT 'active'
);
CREATE TABLE orphans (
  id SERIAL PRIMARY KEY
);
"#,
    )
    .unwrap();

    let default_with_unused = sqlcx_bin()
        .args(["stats", "--json"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(default_with_unused.status.success());
    let v2: serde_json::Value = serde_json::from_slice(&default_with_unused.stdout).unwrap();
    assert_eq!(v2["summary"]["unusedTableCount"], 1);

    let strict_fail = sqlcx_bin()
        .args(["stats", "--strict"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(!strict_fail.status.success());
    assert!(String::from_utf8_lossy(&strict_fail.stderr).contains("stats strict check failed"));
}

#[test]
fn cli_fmt_formats_and_check_enforces_ci_idempotence() {
    let dir = tempfile::tempdir().unwrap();
    let sql_dir = dir.path().join("sql");
    std::fs::create_dir_all(sql_dir.join("queries")).unwrap();
    std::fs::write(
        dir.path().join("sqlcx.toml"),
        "sql = './sql'\nparser = \"postgres\"\n\n[[targets]]\nlanguage = \"typescript\"\nout = './src/db'\nschema = \"typebox\"\ndriver = \"pg\"\n",
    )
    .unwrap();
    std::fs::write(
        sql_dir.join("schema.sql"),
        "CREATE TABLE users (\n  id SERIAL PRIMARY KEY,\n  email TEXT NOT NULL\n);\n",
    )
    .unwrap();
    let query_file = sql_dir.join("queries/users.sql");
    let messy = "--   name:   FindUser   :ONE\n-- Leading note\nselect   id,email from   users where email = sqlc.narg( 'email' ) and id > $1\n";
    std::fs::write(&query_file, messy).unwrap();

    // 1. `--check` fails without modifying disk
    let check_fail = sqlcx_bin()
        .args(["fmt", "--check"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(!check_fail.status.success());
    let stdout = String::from_utf8_lossy(&check_fail.stdout);
    assert!(
        stdout.contains("would reformat sql/queries/users.sql"),
        "{stdout}"
    );
    assert_eq!(std::fs::read_to_string(&query_file).unwrap(), messy);

    // 2. `sqlcx fmt --json` formats in place
    let fmt_run = sqlcx_bin()
        .args(["fmt", "--json"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(
        fmt_run.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&fmt_run.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&fmt_run.stdout).unwrap();
    assert_eq!(report["checkedFiles"], 1);
    assert_eq!(report["changedFiles"], 1);

    let after = std::fs::read_to_string(&query_file).unwrap();
    assert!(after.contains("-- name: FindUser :one\n"), "{after}");
    assert!(after.contains("-- Leading note\n"), "{after}");
    assert!(
        after.contains(
            "SELECT id, email\nFROM users\nWHERE email = sqlc.narg('email')\n  AND id > $1;\n"
        ),
        "{after}"
    );

    // 3. Second `--check` passes with exit 0 (strictly idempotent)
    let check_ok = sqlcx_bin()
        .args(["fmt", "--check", "--json"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(
        check_ok.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&check_ok.stderr)
    );
    let ok_json: serde_json::Value = serde_json::from_slice(&check_ok.stdout).unwrap();
    assert_eq!(ok_json["changedFiles"], 0);

    // 4. Explicit file path argument works without reading config
    let standalone = dir.path().join("adhoc.sql");
    std::fs::write(&standalone, "-- name: Ping :one\nselect 1\n").unwrap();
    let adhoc_check = sqlcx_bin()
        .args(["fmt", "--check", "adhoc.sql"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(!adhoc_check.status.success());
    let adhoc_fmt = sqlcx_bin()
        .args(["fmt", "adhoc.sql"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(adhoc_fmt.status.success());
    assert_eq!(
        std::fs::read_to_string(&standalone).unwrap(),
        "-- name: Ping :one\nSELECT 1;\n"
    );
}

#[test]
fn cli_graph_outputs_human_json_and_mermaid_offline() {
    let dir = tempfile::tempdir().unwrap();
    let sql_dir = dir.path().join("sql");
    std::fs::create_dir_all(sql_dir.join("queries")).unwrap();
    std::fs::write(
        dir.path().join("sqlcx.toml"),
        "sql = './sql'\nparser = \"postgres\"\n\n[[targets]]\nlanguage = \"typescript\"\nout = './src/db'\nschema = \"typebox\"\ndriver = \"pg\"\n",
    )
    .unwrap();
    std::fs::write(
        sql_dir.join("schema.sql"),
        r#"
CREATE TABLE orgs (
  id SERIAL PRIMARY KEY,
  slug TEXT NOT NULL UNIQUE
);

CREATE TABLE users (
  id SERIAL PRIMARY KEY,
  org_id INTEGER NOT NULL REFERENCES orgs(id),
  email TEXT NOT NULL UNIQUE
);

CREATE VIEW org_users AS
SELECT u.id, u.email, o.slug AS org_slug
FROM users u
INNER JOIN orgs o ON o.id = u.org_id;
"#,
    )
    .unwrap();
    std::fs::write(
        sql_dir.join("queries/users.sql"),
        r#"
-- name: ListOrgUsers :many
SELECT id, email, org_slug FROM org_users WHERE org_slug = $1;

-- name: CreateUser :one
INSERT INTO users (org_id, email) VALUES ($1, $2) RETURNING id, email;
"#,
    )
    .unwrap();

    // 1. Default human output (zero disk writes)
    let human_out = sqlcx_bin()
        .arg("graph")
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(
        human_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&human_out.stderr)
    );
    let human = String::from_utf8_lossy(&human_out.stdout);
    assert!(
        human.contains("2 table(s), 1 view(s), 0 materialized view(s), 2 query(s)"),
        "{human}"
    );
    assert!(
        human.contains("table:users -> table:orgs (org_id -> id)"),
        "{human}"
    );
    assert!(
        human.contains("query:ListOrgUsers reads view:org_users"),
        "{human}"
    );
    assert!(
        human.contains("query:CreateUser writes (insert) table:users"),
        "{human}"
    );
    assert!(!dir.path().join(".sqlcx").exists());
    assert!(!dir.path().join("src/db").exists());

    // 2. JSON output
    let json_out = sqlcx_bin()
        .args(["graph", "--json"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(json_out.status.success());
    let v: serde_json::Value = serde_json::from_slice(&json_out.stdout).unwrap();
    assert_eq!(v["summary"]["tableCount"], 2);
    assert_eq!(v["summary"]["viewCount"], 1);
    assert_eq!(v["summary"]["queryCount"], 2);
    assert_eq!(v["summary"]["foreignKeyEdgeCount"], 1);
    assert_eq!(v["summary"]["viewDependencyEdgeCount"], 2);
    assert_eq!(v["summary"]["queryReadEdgeCount"], 1);
    assert_eq!(v["summary"]["queryWriteEdgeCount"], 1);

    // 3. Mermaid output
    let mermaid_out = sqlcx_bin()
        .args(["graph", "--mermaid"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(mermaid_out.status.success());
    let mermaid = String::from_utf8_lossy(&mermaid_out.stdout);
    assert!(mermaid.starts_with("flowchart LR\n"), "{mermaid}");
    assert!(
        mermaid.contains("table_users -->|\"fk: org_id -> id\"| table_orgs"),
        "{mermaid}"
    );
    assert!(
        mermaid.contains("view_org_users -.->|\"depends_on\"| table_users"),
        "{mermaid}"
    );
    assert!(
        mermaid.contains("query_ListOrgUsers -->|\"reads\"| view_org_users"),
        "{mermaid}"
    );
    assert!(
        mermaid.contains("query_CreateUser ==>|\"writes (insert)\"| table_users"),
        "{mermaid}"
    );
}

#[test]
fn cli_wave6_end_to_end_named_params_views_enums_fmt_and_graph() {
    let dir = tempfile::tempdir().unwrap();
    let sql_dir = dir.path().join("sql");
    std::fs::create_dir_all(sql_dir.join("queries")).unwrap();
    std::fs::write(
        dir.path().join("sqlcx.toml"),
        r#"sql = './sql'
parser = "postgres"

[[targets]]
language = "typescript"
out = './gen/ts'
schema = "typebox"
driver = "pg"

[[targets]]
language = "rust"
out = './gen/rs'
schema = "serde"
driver = "sqlx"

[[targets]]
language = "python"
out = './gen/py'
schema = "pydantic"
driver = "psycopg"

[[targets]]
language = "go"
out = './gen/go'
schema = "structs"
driver = "pgx"
"#,
    )
    .unwrap();

    std::fs::write(
        sql_dir.join("schema.sql"),
        r#"
CREATE TYPE member_tier AS ENUM ('free', 'pro', 'enterprise');

CREATE TABLE orgs (
  id SERIAL PRIMARY KEY,
  slug TEXT NOT NULL UNIQUE,
  tier member_tier NOT NULL DEFAULT 'free'
);

CREATE TABLE users (
  id SERIAL PRIMARY KEY,
  org_id INTEGER NOT NULL REFERENCES orgs(id),
  email TEXT NOT NULL UNIQUE,
  -- @enum("admin", "member")
  role TEXT NOT NULL DEFAULT 'member'
);

CREATE VIEW org_members AS
SELECT u.id AS user_id, u.email, u.role, o.slug AS org_slug, o.tier AS org_tier
FROM users u
INNER JOIN orgs o ON o.id = u.org_id;
"#,
    )
    .unwrap();

    std::fs::write(
        sql_dir.join("queries/members.sql"),
        "--   name:   FindOrgMembers   :MANY\nselect user_id,email,role,org_slug,org_tier from org_members where (sqlc.narg( 'email' ) is null or email = sqlc.narg('email')) and org_slug = @org_slug\n",
    )
    .unwrap();

    // 1. fmt --check detects unformatted file, fmt fixes it, second --check passes
    assert!(
        !sqlcx_bin()
            .args(["fmt", "--check"])
            .current_dir(dir.path())
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(
        sqlcx_bin()
            .arg("fmt")
            .current_dir(dir.path())
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(
        sqlcx_bin()
            .args(["fmt", "--check"])
            .current_dir(dir.path())
            .output()
            .unwrap()
            .status
            .success()
    );

    // 2. graph --json and --mermaid trace FK, view dependencies, and query read lineage
    let graph_json_out = sqlcx_bin()
        .args(["graph", "--json"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(graph_json_out.status.success());
    let g: serde_json::Value = serde_json::from_slice(&graph_json_out.stdout).unwrap();
    assert_eq!(g["summary"]["tableCount"], 2);
    assert_eq!(g["summary"]["viewCount"], 1);
    assert_eq!(g["summary"]["foreignKeyEdgeCount"], 1);
    assert_eq!(g["summary"]["viewDependencyEdgeCount"], 2);
    assert_eq!(g["summary"]["queryReadEdgeCount"], 1);

    let graph_mmd_out = sqlcx_bin()
        .args(["graph", "--mermaid"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(graph_mmd_out.status.success());
    let mmd = String::from_utf8_lossy(&graph_mmd_out.stdout);
    assert!(
        mmd.contains("query_FindOrgMembers -->|\"reads\"| view_org_members"),
        "{mmd}"
    );

    // 3. generate emits clean typed code across TS, Rust, Python, and Go
    let gen_out = sqlcx_bin()
        .arg("generate")
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(
        gen_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&gen_out.stderr)
    );

    let ts_q = std::fs::read_to_string(dir.path().join("gen/ts/members.queries.ts")).unwrap();
    assert!(ts_q.contains("email: string | null;"), "{ts_q}");
    assert!(ts_q.contains("org_slug: string;"), "{ts_q}");

    let rs_models = std::fs::read_to_string(dir.path().join("gen/rs/models.rs")).unwrap();
    assert!(rs_models.contains("pub enum MemberTier"), "{rs_models}");
    assert!(rs_models.contains("pub enum UsersRole"), "{rs_models}");

    let rs_q = std::fs::read_to_string(dir.path().join("gen/rs/members_queries.rs")).unwrap();
    assert!(
        rs_q.contains("email: Option<&str>, org_slug: &str"),
        "{rs_q}"
    );

    let py_q = std::fs::read_to_string(dir.path().join("gen/py/members_queries.py")).unwrap();
    assert!(py_q.contains("email: str | None"), "{py_q}");

    let go_models = std::fs::read_to_string(dir.path().join("gen/go/models.go")).unwrap();
    assert!(go_models.contains("type MemberTier string"), "{go_models}");
    assert!(go_models.contains("type UsersRole string"), "{go_models}");

    let go_q = std::fs::read_to_string(dir.path().join("gen/go/members.queries.go")).unwrap();
    assert!(go_q.contains("email *string, org_slug string"), "{go_q}");
}
