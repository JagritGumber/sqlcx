// TypeScript e2e: runs `tsc --noEmit` on the generated output for every
// supported (schema, driver) combination. Uses the project-local
// `node_modules/.bin/tsc` installed by `npm --prefix <base> ci` and skips
// gracefully when those devDependencies are not installed.

mod common;

use common::{Dialect, generate, run_cmd, workspace_root, write_files};
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Mutex, OnceLock};

fn serialize_tsc() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn local_tsc_bin(typecheck_base: &str) -> PathBuf {
    let bin_name = if cfg!(windows) { "tsc.cmd" } else { "tsc" };
    workspace_root()
        .join(typecheck_base)
        .join("node_modules")
        .join(".bin")
        .join(bin_name)
}

fn run_tsc(typecheck_base: &str, subdir: &str, schema: &str, driver: &str, dialect: Dialect) {
    let tsc = local_tsc_bin(typecheck_base);
    if !tsc.exists() {
        eprintln!(
            "Skipping TS typecheck ({schema}, {driver}): {} not found (run `npm --prefix {typecheck_base} ci`)",
            tsc.display()
        );
        return;
    }

    // Multiple tests target the same tsconfig.json (`include: ["generated/**/*.ts"]`),
    // so serialize writes and tsc invocations to avoid races on `generated/`.
    let _guard = serialize_tsc().lock().unwrap_or_else(|p| p.into_inner());

    let files = generate("typescript", schema, driver, dialect);
    let gen_root = workspace_root().join(typecheck_base).join("generated");
    let _ = std::fs::remove_dir_all(&gen_root);
    let gen_dir = gen_root.join(subdir);
    write_files(&gen_dir, &files);

    let tsconfig = format!("{typecheck_base}/tsconfig.json");
    let mut cmd = Command::new(&tsc);
    cmd.args(["--noEmit", "--project", &tsconfig])
        .current_dir(workspace_root());

    let result = run_cmd(&mut cmd, &format!("tsc ({schema}, {driver})"));
    let _ = std::fs::remove_dir_all(&gen_dir);
    match result {
        Ok(true) => {}
        Ok(false) => eprintln!("Skipping TS typecheck: tsc not runnable"),
        Err(e) => panic!("{e}"),
    }
}

#[test]
fn typebox_bunsql_typechecks() {
    run_tsc(
        "tests/typecheck",
        "typebox-bunsql",
        "typebox",
        "bun-sql",
        Dialect::Postgres,
    );
}

#[test]
fn zod_v4_bunsql_typechecks() {
    run_tsc(
        "tests/typecheck",
        "zod-bunsql",
        "zod",
        "bun-sql",
        Dialect::Postgres,
    );
}

#[test]
fn zod_v3_bunsql_typechecks() {
    run_tsc(
        "tests/typecheck-zod3",
        "zod3-bunsql",
        "zod/v3",
        "bun-sql",
        Dialect::Postgres,
    );
}

#[test]
fn typebox_pg_typechecks() {
    run_tsc(
        "tests/typecheck",
        "typebox-pg",
        "typebox",
        "pg",
        Dialect::Postgres,
    );
}

#[test]
fn typebox_mysql2_typechecks() {
    run_tsc(
        "tests/typecheck",
        "typebox-mysql2",
        "typebox",
        "mysql2",
        Dialect::Mysql,
    );
}

#[test]
fn typebox_better_sqlite3_typechecks() {
    run_tsc(
        "tests/typecheck",
        "typebox-bettersqlite3",
        "typebox",
        "better-sqlite3",
        Dialect::Sqlite,
    );
}
