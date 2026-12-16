#[cfg(feature = "migrate")]
mod migrate_cmd;

use std::path::PathBuf;

use clap::{Parser, Subcommand};
use schemars::schema_for;
use sqlcx_core::config::SqlcxConfig;
#[cfg(feature = "migrate")]
use sqlcx_core::config::load_config;
use sqlcx_orm::{
    PipelineMode, diff_schema_paths, format_sql_paths, graph_project, inspect_project,
    lint_project, run_pipeline_with_mode, stats_project,
};

#[derive(Parser)]
#[command(
    name = "sqlcx",
    version,
    about = "SQL-first cross-language type-safe code generator"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Parse SQL and generate type-safe code for all targets
    Generate {
        /// Validate config, SQL, and generated outputs without writing files
        #[arg(long)]
        dry_run: bool,
    },
    /// Validate SQL files, config, queries, and targets without writing files
    Check,
    /// Inspect parsed schema tables, enums, inferred query signatures, and targets offline
    Inspect {
        /// Output structured JSON to stdout
        #[arg(long)]
        json: bool,
    },
    /// Compare two SQL schemas (files or directories) and generate a migration plan offline
    Diff {
        /// Baseline (old) SQL schema file or directory
        from: PathBuf,
        /// Target (new) SQL schema file or directory
        to: PathBuf,
        /// SQL dialect parser (postgres, mysql, sqlite); defaults to sqlcx.toml parser or postgres
        #[arg(long)]
        parser: Option<String>,
        /// Output structured JSON diff report to stdout
        #[arg(long, conflicts_with = "sql")]
        json: bool,
        /// Output only the generated SQL migration plan to stdout
        #[arg(long, conflicts_with = "json")]
        sql: bool,
        /// Fail with a non-zero exit code if destructive or breaking migration operations are detected
        #[arg(long)]
        check_destructive: bool,
    },
    /// Lint SQL queries and schema usage offline
    Lint {
        /// Output structured JSON lint report to stdout
        #[arg(long)]
        json: bool,
        /// Treat warnings as errors (exit non-zero on any lint finding)
        #[arg(long)]
        strict: bool,
    },
    /// Report offline schema, query, parameter, coverage, and target metrics
    Stats {
        /// Output structured JSON stats report to stdout
        #[arg(long)]
        json: bool,
        /// Exit non-zero if unused schema items or lint issues are present
        #[arg(long)]
        strict: bool,
    },
    /// Canonicalize and format SQL query files deterministically
    Fmt {
        /// Optional SQL file or directory paths to format (defaults to project query files)
        paths: Vec<PathBuf>,
        /// Check formatting without modifying files (exit non-zero if changes are needed)
        #[arg(long)]
        check: bool,
        /// Output structured JSON format report to stdout
        #[arg(long)]
        json: bool,
    },
    /// Trace offline table foreign keys, view dependencies, and query read/write lineage
    Graph {
        /// Output structured JSON lineage graph to stdout
        #[arg(long, conflicts_with = "mermaid")]
        json: bool,
        /// Output Mermaid flowchart LR diagram to stdout
        #[arg(long, conflicts_with = "json")]
        mermaid: bool,
    },
    /// Scaffold a new sqlcx project
    Init,
    /// Emit JSON Schema for config validation
    Schema,
    /// Manage database migrations
    #[cfg(feature = "migrate")]
    Migrate {
        #[command(subcommand)]
        cmd: migrate_cmd::MigrateCommand,
    },
}

fn main() {
    let cli = Cli::parse();
    if let Err(e) = run(cli) {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

fn run(cli: Cli) -> sqlcx_core::error::Result<()> {
    match cli.command {
        Commands::Generate { dry_run } => {
            let mode = if dry_run {
                PipelineMode::DryRun
            } else {
                PipelineMode::Generate
            };
            run_pipeline_with_mode(mode)
        }
        Commands::Check => run_pipeline_with_mode(PipelineMode::Check),
        Commands::Inspect { json } => {
            let cwd = std::env::current_dir()?;
            let report = inspect_project(&cwd)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print!("{}", report.format_human());
            }
            Ok(())
        }
        Commands::Diff {
            from,
            to,
            parser,
            json,
            sql,
            check_destructive,
        } => {
            let cwd = std::env::current_dir()?;
            let diff = diff_schema_paths(&from, &to, parser.as_deref(), &cwd)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&diff)?);
            } else if sql {
                print!("{}", diff.format_migration_sql());
            } else {
                print!("{}", diff.format_human());
            }
            if check_destructive {
                let analysis = diff.analyze_destructive();
                if !analysis.safe {
                    eprint!("{}", analysis.format_human());
                    return Err(sqlcx_core::error::SqlcxError::Migrate(format!(
                        "destructive safety check failed: {} breaking operation(s) detected",
                        analysis.destructive_count
                    )));
                }
            }
            Ok(())
        }
        Commands::Lint { json, strict } => {
            let cwd = std::env::current_dir()?;
            let report = lint_project(&cwd)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print!("{}", report.format_human());
            }
            if report.has_errors() || (strict && report.has_findings()) {
                return Err(sqlcx_core::error::SqlcxError::ConfigInvalid(format!(
                    "lint failed: {} error(s), {} warning(s)",
                    report.summary.errors, report.summary.warnings
                )));
            }
            Ok(())
        }
        Commands::Stats { json, strict } => {
            let cwd = std::env::current_dir()?;
            let report = stats_project(&cwd)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print!("{}", report.format_human());
            }
            if strict && report.has_strict_issues() {
                return Err(sqlcx_core::error::SqlcxError::ConfigInvalid(format!(
                    "stats strict check failed: {} lint error(s), {} lint warning(s), {} unused table(s), {} unused column(s)",
                    report.summary.lint_error_count,
                    report.summary.lint_warning_count,
                    report.summary.unused_table_count,
                    report.summary.unused_column_count
                )));
            }
            Ok(())
        }
        Commands::Fmt { paths, check, json } => {
            let cwd = std::env::current_dir()?;
            let report = format_sql_paths(&cwd, &paths, check)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print!("{}", report.format_human());
            }
            if check && report.changed_files > 0 {
                return Err(sqlcx_core::error::SqlcxError::ConfigInvalid(format!(
                    "formatting check failed: {} file(s) need formatting",
                    report.changed_files
                )));
            }
            Ok(())
        }
        Commands::Graph { json, mermaid } => {
            let cwd = std::env::current_dir()?;
            let graph = graph_project(&cwd)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&graph)?);
            } else if mermaid {
                print!("{}", graph.format_mermaid());
            } else {
                print!("{}", graph.format_human());
            }
            Ok(())
        }
        Commands::Init => run_init(),
        Commands::Schema => run_schema(),
        #[cfg(feature = "migrate")]
        Commands::Migrate { cmd } => {
            let cwd = std::env::current_dir()?;
            let config = load_config(&cwd)?;
            let should_regen = migrate_cmd::run(&cwd, &config, cmd)?;
            if should_regen {
                eprintln!("Re-generating typed clients...");
                run_pipeline_with_mode(PipelineMode::Generate)?;
            }
            Ok(())
        }
    }
}

fn run_init() -> sqlcx_core::error::Result<()> {
    let cwd = std::env::current_dir()?;

    let config_path = cwd.join("sqlcx.toml");
    if config_path.exists() {
        return Err(sqlcx_core::error::SqlcxError::ConfigInvalid(
            "sqlcx.toml already exists in this directory".to_string(),
        ));
    }

    let sql_dir = cwd.join("sql");
    let queries_dir = sql_dir.join("queries");
    let migrations_dir = sql_dir.join("migrations");
    std::fs::create_dir_all(&queries_dir)?;
    std::fs::create_dir_all(&migrations_dir)?;

    std::fs::write(
        &config_path,
        r#"sql    = "./sql"
parser = "postgres"

[[targets]]
language = "typescript"
out      = "./src/db"
schema   = "typebox"
driver   = "bun-sql"

[migrate]
dir             = "./sql/migrations"
auto_regenerate = true
# database_url  = "postgres://user:pass@localhost:5432/mydb"
# or set SQLCX_DATABASE_URL in your environment
"#,
    )?;

    std::fs::write(
        sql_dir.join("schema.sql"),
        r#"CREATE TABLE users (
  id         SERIAL      PRIMARY KEY,
  name       TEXT        NOT NULL,
  email      TEXT        NOT NULL UNIQUE,
  created_at TIMESTAMP   NOT NULL DEFAULT NOW()
);
"#,
    )?;

    std::fs::write(
        queries_dir.join("users.sql"),
        r#"-- name: GetUser :one
SELECT * FROM users WHERE id = $1;

-- name: ListUsers :many
SELECT id, name, email FROM users ORDER BY created_at DESC;

-- name: CreateUser :exec
INSERT INTO users (name, email) VALUES ($1, $2);
"#,
    )?;

    eprintln!("Created sqlcx.toml");
    eprintln!("Created sql/schema.sql");
    eprintln!("Created sql/queries/users.sql");
    eprintln!("Created sql/migrations/");
    eprintln!();
    eprintln!("Run `sqlcx generate` to generate typed code.");
    eprintln!("Run `sqlcx migrate new <name>` to create your first migration.");
    Ok(())
}

fn run_schema() -> sqlcx_core::error::Result<()> {
    let schema = schema_for!(SqlcxConfig);
    println!("{}", serde_json::to_string_pretty(&schema)?);
    Ok(())
}
