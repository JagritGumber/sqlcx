// Codegen pipeline: load config, validate SQL/IR/targets, run generators, write output.

use serde::{Deserialize, Serialize};
use sqlcx_core::{
    cache::{SqlFile, compute_hash, read_cache, write_cache},
    config::{SqlcxConfig, TargetConfig, load_config},
    error::SqlcxError,
    formatter::{FormatFileResult, FormatReport, format_sql_file},
    generator::{GeneratedFile, resolve_language},
    graph::{LineageGraph, graph_sql},
    ir::{ColumnDef, EnumDef, ParamDef, QueryCommand, SqlcxIR, TableDef},
    linter::{LintReport, LintRule, lint_sql},
    parser::resolve_parser,
    schema_diff::{SchemaDiff, diff_schema_sql},
    utils::pascal_case,
};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PipelineMode {
    /// Parse, validate, update cache, and write generated files to disk.
    Generate,
    /// Parse, validate, run codegen in memory, and report planned outputs without writing anything.
    DryRun,
    /// Parse, validate config/SQL/IR/targets without writing cache or generated files.
    Check,
}

pub fn run_pipeline(write_output: bool) -> sqlcx_core::error::Result<()> {
    let mode = if write_output {
        PipelineMode::Generate
    } else {
        PipelineMode::Check
    };
    run_pipeline_with_mode(mode)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InspectSummary {
    pub table_count: usize,
    pub enum_count: usize,
    pub query_count: usize,
    pub target_count: usize,
    pub generated_file_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InspectQuerySignature {
    pub name: String,
    pub command: QueryCommand,
    pub source_file: String,
    pub sql: String,
    pub params: Vec<ParamDef>,
    pub returns: Vec<ColumnDef>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InspectTargetSummary {
    pub language: String,
    pub schema: String,
    pub driver: String,
    pub out: String,
    pub overrides: BTreeMap<String, String>,
    pub files: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InspectReport {
    pub parser: String,
    pub sql_dir: String,
    pub summary: InspectSummary,
    pub tables: Vec<TableDef>,
    pub enums: Vec<EnumDef>,
    pub queries: Vec<InspectQuerySignature>,
    pub targets: Vec<InspectTargetSummary>,
}

impl InspectReport {
    pub fn format_human(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!(
            "Parser: {} (sql: {})\n",
            self.parser, self.sql_dir
        ));
        out.push_str(&format!(
            "Summary: {} tables, {} enums, {} queries, {} targets, {} files\n",
            self.summary.table_count,
            self.summary.enum_count,
            self.summary.query_count,
            self.summary.target_count,
            self.summary.generated_file_count
        ));

        if !self.enums.is_empty() {
            out.push_str("\nEnums:\n");
            for e in &self.enums {
                out.push_str(&format!("  - {} ({})\n", e.name, e.values.join(", ")));
            }
        }

        if !self.tables.is_empty() {
            out.push_str("\nTables:\n");
            for t in &self.tables {
                let cols: Vec<String> = t
                    .columns
                    .iter()
                    .map(|c| {
                        let null = if c.nullable { "?" } else { "" };
                        format!("{}:{}{}", c.name, c.sql_type.normalized, null)
                    })
                    .collect();
                out.push_str(&format!("  - {} ({})\n", t.name, cols.join(", ")));
            }
        }

        if !self.queries.is_empty() {
            out.push_str("\nQueries:\n");
            for q in &self.queries {
                let cmd = match q.command {
                    QueryCommand::One => ":one",
                    QueryCommand::Many => ":many",
                    QueryCommand::Exec => ":exec",
                    QueryCommand::ExecResult => ":execresult",
                    QueryCommand::BatchExec => ":batchexec",
                };
                let params: Vec<String> = q
                    .params
                    .iter()
                    .map(|p| format!("{}:{}", p.name, p.sql_type.normalized))
                    .collect();
                let returns: Vec<String> = q
                    .returns
                    .iter()
                    .map(|c| {
                        let name = c.alias.as_deref().unwrap_or(&c.name);
                        let null = if c.nullable { "?" } else { "" };
                        format!("{}:{}{}", name, c.sql_type.normalized, null)
                    })
                    .collect();
                out.push_str(&format!(
                    "  - {} {} ({}) -> [{}] ({})\n",
                    q.name,
                    cmd,
                    params.join(", "),
                    returns.join(", "),
                    q.source_file
                ));
            }
        }

        if !self.targets.is_empty() {
            out.push_str("\nTargets:\n");
            for t in &self.targets {
                out.push_str(&format!(
                    "  - {} [schema={}, driver={}, out={}] -> {}\n",
                    t.language,
                    t.schema,
                    t.driver,
                    t.out,
                    t.files.join(", ")
                ));
            }
        }

        out
    }
}

struct LoadedProject {
    config: SqlcxConfig,
    ir: SqlcxIR,
    outputs_by_dir: BTreeMap<PathBuf, Vec<GeneratedFile>>,
    target_summaries: Vec<InspectTargetSummary>,
    target_bytes: Vec<usize>,
    total_files: usize,
}

fn load_and_validate_project(
    cwd: &Path,
    write_cache_on_miss: bool,
    verbose: bool,
) -> sqlcx_core::error::Result<LoadedProject> {
    if verbose {
        eprintln!("Loading config from {}", cwd.display());
    }
    let config = load_config(cwd)?;

    validate_config(&config)?;

    let sql_dir = resolve_path(cwd, &config.sql);
    if !sql_dir.exists() {
        return Err(SqlcxError::ConfigInvalid(format!(
            "SQL directory does not exist: {}",
            sql_dir.display()
        )));
    }
    if !sql_dir.is_dir() {
        return Err(SqlcxError::ConfigInvalid(format!(
            "SQL path is not a directory: {}",
            sql_dir.display()
        )));
    }

    let sql_dir_canon = std::fs::canonicalize(&sql_dir).unwrap_or_else(|_| sql_dir.clone());
    let mut excluded_dirs = Vec::new();
    let default_migrations = sql_dir_canon.join("migrations");
    if default_migrations.exists() {
        excluded_dirs
            .push(std::fs::canonicalize(&default_migrations).unwrap_or(default_migrations));
    }
    if let Some(mig) = &config.migrate {
        let mig_dir = resolve_path(cwd, &mig.dir);
        if mig_dir.exists() {
            excluded_dirs.push(std::fs::canonicalize(&mig_dir).unwrap_or(mig_dir));
        }
    }

    if verbose {
        eprintln!("Scanning SQL files in {}", sql_dir.display());
    }
    let all_sql = collect_sql_files(&sql_dir_canon, &excluded_dirs)?;
    if all_sql.is_empty() {
        return Err(SqlcxError::ConfigInvalid(format!(
            "no .sql files found in {}",
            sql_dir.display()
        )));
    }

    let sql_file_structs: Vec<SqlFile> = all_sql
        .iter()
        .map(|p| -> sqlcx_core::error::Result<SqlFile> {
            Ok(SqlFile {
                path: p.to_string_lossy().into_owned(),
                content: std::fs::read_to_string(p)?,
            })
        })
        .collect::<sqlcx_core::error::Result<Vec<_>>>()?;

    let queries_dir = sql_dir_canon.join("queries");
    let (schema_files, query_files) = partition_sql_files(&queries_dir, &sql_file_structs);

    // Ensure parser is valid before reading cache so invalid parser always errors cleanly.
    let _ = resolve_parser(&config.parser)?;

    let hash = compute_hash(&sql_file_structs, &config.parser);
    let cache_dir = cwd.join(".sqlcx");

    let ir = if let Some(cached) = read_cache(&cache_dir, &hash)? {
        if verbose {
            eprintln!("Cache hit: using cached IR");
        }
        cached
    } else {
        if verbose {
            eprintln!("Cache miss: parsing SQL files");
        }
        let ir = build_ir(&config.parser, &schema_files, &query_files)?;
        if write_cache_on_miss {
            write_cache(&cache_dir, &ir, &hash)?;
        }
        ir
    };

    validate_ir(&ir)?;

    let validated_targets = validate_targets(&config)?;
    let mut outputs_by_dir: BTreeMap<PathBuf, Vec<GeneratedFile>> = BTreeMap::new();
    let mut target_summaries = Vec::with_capacity(validated_targets.len());
    let mut target_bytes = Vec::with_capacity(validated_targets.len());
    let mut total_files = 0usize;

    for (target, merged_target, plugin) in validated_targets {
        let files = plugin.generate(&ir, &merged_target)?;
        let out_dir = normalize_path(&resolve_path(cwd, &target.out));
        let entry = outputs_by_dir.entry(out_dir.clone()).or_default();
        let mut target_file_paths = Vec::with_capacity(files.len());
        let mut bytes_for_target = 0usize;
        for file in files {
            if entry.iter().any(|existing| existing.path == file.path) {
                return Err(SqlcxError::ConfigInvalid(format!(
                    "multiple targets emit the same output file `{}` in `{}`",
                    file.path,
                    out_dir.display()
                )));
            }
            bytes_for_target += file.content.len();
            target_file_paths.push(file.path.clone());
            entry.push(file);
            total_files += 1;
        }
        target_file_paths.sort();
        let overrides: BTreeMap<String, String> = merged_target.overrides.into_iter().collect();
        target_summaries.push(InspectTargetSummary {
            language: target.language,
            schema: target.schema,
            driver: target.driver,
            out: target.out,
            overrides,
            files: target_file_paths,
        });
        target_bytes.push(bytes_for_target);
    }

    Ok(LoadedProject {
        config,
        ir,
        outputs_by_dir,
        target_summaries,
        target_bytes,
        total_files,
    })
}

fn display_relative_path(cwd_canon: &Path, path_str: &str) -> String {
    let p = Path::new(path_str);
    let rel = p.strip_prefix(cwd_canon).unwrap_or(p);
    rel.to_string_lossy().replace('\\', "/")
}

/// Run offline project inspection (zero disk writes) returning structured metadata
/// about tables, enums, inferred query signatures, and configured targets.
pub fn inspect_project(cwd: &Path) -> sqlcx_core::error::Result<InspectReport> {
    let loaded = load_and_validate_project(cwd, false, false)?;
    let cwd_canon = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());

    let queries: Vec<InspectQuerySignature> = loaded
        .ir
        .queries
        .into_iter()
        .map(|q| InspectQuerySignature {
            name: q.name,
            command: q.command,
            source_file: display_relative_path(&cwd_canon, &q.source_file),
            sql: q.sql,
            params: q.params,
            returns: q.returns,
        })
        .collect();

    let summary = InspectSummary {
        table_count: loaded.ir.tables.len(),
        enum_count: loaded.ir.enums.len(),
        query_count: queries.len(),
        target_count: loaded.target_summaries.len(),
        generated_file_count: loaded.total_files,
    };

    Ok(InspectReport {
        parser: loaded.config.parser,
        sql_dir: loaded.config.sql,
        summary,
        tables: loaded.ir.tables,
        enums: loaded.ir.enums,
        queries,
        targets: loaded.target_summaries,
    })
}

/// Run offline SQL query and schema linting over the project in `cwd` (zero disk writes).
pub fn lint_project(cwd: &Path) -> sqlcx_core::error::Result<LintReport> {
    let config = load_config(cwd)?;
    validate_config(&config)?;

    let sql_dir = resolve_path(cwd, &config.sql);
    if !sql_dir.exists() {
        return Err(SqlcxError::ConfigInvalid(format!(
            "SQL directory does not exist: {}",
            sql_dir.display()
        )));
    }
    if !sql_dir.is_dir() {
        return Err(SqlcxError::ConfigInvalid(format!(
            "SQL path is not a directory: {}",
            sql_dir.display()
        )));
    }

    let sql_dir_canon = std::fs::canonicalize(&sql_dir).unwrap_or_else(|_| sql_dir.clone());
    let mut excluded_dirs = Vec::new();
    let default_migrations = sql_dir_canon.join("migrations");
    if default_migrations.exists() {
        excluded_dirs
            .push(std::fs::canonicalize(&default_migrations).unwrap_or(default_migrations));
    }
    if let Some(mig) = &config.migrate {
        let mig_dir = resolve_path(cwd, &mig.dir);
        if mig_dir.exists() {
            excluded_dirs.push(std::fs::canonicalize(&mig_dir).unwrap_or(mig_dir));
        }
    }

    let all_sql = collect_sql_files(&sql_dir_canon, &excluded_dirs)?;
    if all_sql.is_empty() {
        return Err(SqlcxError::ConfigInvalid(format!(
            "no .sql files found in {}",
            sql_dir.display()
        )));
    }

    let sql_file_structs: Vec<SqlFile> = all_sql
        .iter()
        .map(|p| -> sqlcx_core::error::Result<SqlFile> {
            Ok(SqlFile {
                path: p.to_string_lossy().into_owned(),
                content: std::fs::read_to_string(p)?,
            })
        })
        .collect::<sqlcx_core::error::Result<Vec<_>>>()?;

    let queries_dir = sql_dir_canon.join("queries");
    let (schema_files, query_files) = partition_sql_files(&queries_dir, &sql_file_structs);

    let mut combined_schema = String::new();
    for path in &schema_files {
        let content = std::fs::read_to_string(path)?;
        if !combined_schema.is_empty() {
            combined_schema.push_str("\n\n");
        }
        combined_schema.push_str(&content);
    }

    let cwd_canon = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let mut query_sources = Vec::with_capacity(query_files.len());
    for path in &query_files {
        let content = std::fs::read_to_string(path)?;
        let rel = display_relative_path(&cwd_canon, &path.to_string_lossy());
        query_sources.push((rel, content));
    }

    lint_sql(&config.parser, &combined_schema, &query_sources)
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CommandBreakdown {
    pub one: usize,
    pub many: usize,
    pub exec: usize,
    pub exec_result: usize,
    pub batch_exec: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct StatsSummary {
    pub table_count: usize,
    pub column_count: usize,
    pub nullable_column_count: usize,
    pub enum_count: usize,
    pub query_file_count: usize,
    pub query_count: usize,
    pub total_param_count: usize,
    pub slice_param_count: usize,
    pub total_return_column_count: usize,
    pub target_count: usize,
    pub generated_file_count: usize,
    pub unused_table_count: usize,
    pub unused_column_count: usize,
    pub lint_error_count: usize,
    pub lint_warning_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TargetStats {
    pub language: String,
    pub schema: String,
    pub driver: String,
    pub out: String,
    pub file_count: usize,
    pub total_bytes: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct StatsReport {
    pub parser: String,
    pub sql_dir: String,
    pub summary: StatsSummary,
    pub commands: CommandBreakdown,
    pub queries_by_file: BTreeMap<String, usize>,
    pub targets: Vec<TargetStats>,
}

impl StatsReport {
    pub fn has_strict_issues(&self) -> bool {
        self.summary.lint_error_count > 0
            || self.summary.lint_warning_count > 0
            || self.summary.unused_table_count > 0
            || self.summary.unused_column_count > 0
    }

    pub fn format_human(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!(
            "Parser: {} (sql: {})\n",
            self.parser, self.sql_dir
        ));
        out.push_str(&format!(
            "Schema: {} table(s), {} column(s) ({} nullable), {} enum(s)\n",
            self.summary.table_count,
            self.summary.column_count,
            self.summary.nullable_column_count,
            self.summary.enum_count
        ));
        out.push_str(&format!(
            "Queries: {} total across {} file(s) (:one={}, :many={}, :exec={}, :execresult={}, :batchexec={})\n",
            self.summary.query_count,
            self.summary.query_file_count,
            self.commands.one,
            self.commands.many,
            self.commands.exec,
            self.commands.exec_result,
            self.commands.batch_exec
        ));
        out.push_str(&format!(
            "Parameters: {} total ({} slice), {} return column(s)\n",
            self.summary.total_param_count,
            self.summary.slice_param_count,
            self.summary.total_return_column_count
        ));
        out.push_str(&format!(
            "Coverage: {} unused table(s), {} unused column(s), {} lint error(s), {} lint warning(s)\n",
            self.summary.unused_table_count,
            self.summary.unused_column_count,
            self.summary.lint_error_count,
            self.summary.lint_warning_count
        ));

        if !self.queries_by_file.is_empty() {
            out.push_str("\nQuery Files:\n");
            for (file, count) in &self.queries_by_file {
                out.push_str(&format!("  - {file}: {count} query(s)\n"));
            }
        }

        if !self.targets.is_empty() {
            out.push_str(&format!(
                "\nTargets: {} target(s), {} generated file(s)\n",
                self.summary.target_count, self.summary.generated_file_count
            ));
            for t in &self.targets {
                out.push_str(&format!(
                    "  - {} [schema={}, driver={}, out={}] -> {} file(s), {} bytes\n",
                    t.language, t.schema, t.driver, t.out, t.file_count, t.total_bytes
                ));
            }
        }

        out
    }
}

/// Compute offline project metrics (schema, queries, commands, coverage, targets) with zero disk writes.
pub fn stats_project(cwd: &Path) -> sqlcx_core::error::Result<StatsReport> {
    let loaded = load_and_validate_project(cwd, false, false)?;
    let lint = lint_project(cwd)?;
    let cwd_canon = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());

    let column_count: usize = loaded.ir.tables.iter().map(|t| t.columns.len()).sum();
    let nullable_column_count: usize = loaded
        .ir
        .tables
        .iter()
        .flat_map(|t| &t.columns)
        .filter(|c| c.nullable)
        .count();

    let mut commands = CommandBreakdown::default();
    let mut queries_by_file: BTreeMap<String, usize> = BTreeMap::new();
    let mut total_param_count = 0usize;
    let mut slice_param_count = 0usize;
    let mut total_return_column_count = 0usize;

    for q in &loaded.ir.queries {
        match q.command {
            QueryCommand::One => commands.one += 1,
            QueryCommand::Many => commands.many += 1,
            QueryCommand::Exec => commands.exec += 1,
            QueryCommand::ExecResult => commands.exec_result += 1,
            QueryCommand::BatchExec => commands.batch_exec += 1,
        }
        let rel = display_relative_path(&cwd_canon, &q.source_file);
        *queries_by_file.entry(rel).or_insert(0) += 1;
        total_param_count += q.params.len();
        slice_param_count += q.params.iter().filter(|p| p.is_slice).count();
        total_return_column_count += q.returns.len();
    }

    let unused_table_count = lint
        .findings
        .iter()
        .filter(|f| f.rule == LintRule::UnusedTable)
        .count();
    let unused_column_count = lint
        .findings
        .iter()
        .filter(|f| f.rule == LintRule::UnusedColumn)
        .count();

    let targets: Vec<TargetStats> = loaded
        .target_summaries
        .into_iter()
        .zip(loaded.target_bytes)
        .map(|(t, total_bytes)| TargetStats {
            language: t.language,
            schema: t.schema,
            driver: t.driver,
            out: t.out,
            file_count: t.files.len(),
            total_bytes,
        })
        .collect();

    let summary = StatsSummary {
        table_count: loaded.ir.tables.len(),
        column_count,
        nullable_column_count,
        enum_count: loaded.ir.enums.len(),
        query_file_count: queries_by_file.len(),
        query_count: loaded.ir.queries.len(),
        total_param_count,
        slice_param_count,
        total_return_column_count,
        target_count: targets.len(),
        generated_file_count: loaded.total_files,
        unused_table_count,
        unused_column_count,
        lint_error_count: lint.summary.errors,
        lint_warning_count: lint.summary.warnings,
    };

    Ok(StatsReport {
        parser: loaded.config.parser,
        sql_dir: loaded.config.sql,
        summary,
        commands,
        queries_by_file,
        targets,
    })
}

fn load_schema_sql_from_path(path: &Path) -> sqlcx_core::error::Result<String> {
    if !path.exists() {
        return Err(SqlcxError::ConfigInvalid(format!(
            "schema path does not exist: {}",
            path.display()
        )));
    }
    if path.is_file() {
        return Ok(std::fs::read_to_string(path)?);
    }
    if !path.is_dir() {
        return Err(SqlcxError::ConfigInvalid(format!(
            "schema path is neither a file nor a directory: {}",
            path.display()
        )));
    }

    let dir_canon = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut excluded = Vec::new();
    for subdir in ["migrations", "queries"] {
        let candidate = dir_canon.join(subdir);
        if candidate.exists() {
            excluded.push(std::fs::canonicalize(&candidate).unwrap_or(candidate));
        }
    }

    let sql_paths = collect_sql_files(&dir_canon, &excluded)?;
    let mut combined = String::new();
    for p in sql_paths {
        let content = std::fs::read_to_string(&p)?;
        if content.contains("-- name:") {
            continue;
        }
        if !combined.is_empty() {
            combined.push_str("\n\n");
        }
        combined.push_str(&content);
    }
    Ok(combined)
}

/// Build an offline schema and query lineage graph for the project in `cwd` (zero disk writes).
pub fn graph_project(cwd: &Path) -> sqlcx_core::error::Result<LineageGraph> {
    let config = load_config(cwd)?;
    validate_config(&config)?;

    let sql_dir = resolve_path(cwd, &config.sql);
    if !sql_dir.exists() {
        return Err(SqlcxError::ConfigInvalid(format!(
            "SQL directory does not exist: {}",
            sql_dir.display()
        )));
    }
    if !sql_dir.is_dir() {
        return Err(SqlcxError::ConfigInvalid(format!(
            "SQL path is not a directory: {}",
            sql_dir.display()
        )));
    }

    let sql_dir_canon = std::fs::canonicalize(&sql_dir).unwrap_or_else(|_| sql_dir.clone());
    let mut excluded_dirs = Vec::new();
    let default_migrations = sql_dir_canon.join("migrations");
    if default_migrations.exists() {
        excluded_dirs
            .push(std::fs::canonicalize(&default_migrations).unwrap_or(default_migrations));
    }
    if let Some(mig) = &config.migrate {
        let mig_dir = resolve_path(cwd, &mig.dir);
        if mig_dir.exists() {
            excluded_dirs.push(std::fs::canonicalize(&mig_dir).unwrap_or(mig_dir));
        }
    }

    let all_sql = collect_sql_files(&sql_dir_canon, &excluded_dirs)?;
    if all_sql.is_empty() {
        return Err(SqlcxError::ConfigInvalid(format!(
            "no .sql files found in {}",
            sql_dir.display()
        )));
    }

    let sql_file_structs: Vec<SqlFile> = all_sql
        .iter()
        .map(|p| -> sqlcx_core::error::Result<SqlFile> {
            Ok(SqlFile {
                path: p.to_string_lossy().into_owned(),
                content: std::fs::read_to_string(p)?,
            })
        })
        .collect::<sqlcx_core::error::Result<Vec<_>>>()?;

    let queries_dir = sql_dir_canon.join("queries");
    let (schema_files, query_files) = partition_sql_files(&queries_dir, &sql_file_structs);

    let mut combined_schema = String::new();
    for path in &schema_files {
        let content = std::fs::read_to_string(path)?;
        if !combined_schema.is_empty() {
            combined_schema.push_str("\n\n");
        }
        combined_schema.push_str(&content);
    }

    let cwd_canon = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let mut query_sources = Vec::with_capacity(query_files.len());
    for path in &query_files {
        let content = std::fs::read_to_string(path)?;
        let rel = display_relative_path(&cwd_canon, &path.to_string_lossy());
        query_sources.push((rel, content));
    }

    graph_sql(&config.parser, &combined_schema, &query_sources)
}

/// Format SQL files in place (or verify formatting in `--check` mode without disk writes).
///
/// When `paths` is empty, formats all query `.sql` files discovered via `sqlcx.toml`.
/// When `paths` is provided, formats the given `.sql` files or directories recursively.
pub fn format_sql_paths(
    cwd: &Path,
    paths: &[PathBuf],
    check: bool,
) -> sqlcx_core::error::Result<FormatReport> {
    let target_files: Vec<PathBuf> = if paths.is_empty() {
        let config = load_config(cwd)?;
        validate_config(&config)?;
        let sql_dir = resolve_path(cwd, &config.sql);
        if !sql_dir.exists() {
            return Err(SqlcxError::ConfigInvalid(format!(
                "SQL directory does not exist: {}",
                sql_dir.display()
            )));
        }
        let sql_dir_canon = std::fs::canonicalize(&sql_dir).unwrap_or_else(|_| sql_dir.clone());
        let mut excluded_dirs = Vec::new();
        let default_migrations = sql_dir_canon.join("migrations");
        if default_migrations.exists() {
            excluded_dirs
                .push(std::fs::canonicalize(&default_migrations).unwrap_or(default_migrations));
        }
        if let Some(mig) = &config.migrate {
            let mig_dir = resolve_path(cwd, &mig.dir);
            if mig_dir.exists() {
                excluded_dirs.push(std::fs::canonicalize(&mig_dir).unwrap_or(mig_dir));
            }
        }
        let all_sql = collect_sql_files(&sql_dir_canon, &excluded_dirs)?;
        let sql_file_structs: Vec<SqlFile> = all_sql
            .iter()
            .map(|p| -> sqlcx_core::error::Result<SqlFile> {
                Ok(SqlFile {
                    path: p.to_string_lossy().into_owned(),
                    content: std::fs::read_to_string(p)?,
                })
            })
            .collect::<sqlcx_core::error::Result<Vec<_>>>()?;
        let queries_dir = sql_dir_canon.join("queries");
        let (_, query_files) = partition_sql_files(&queries_dir, &sql_file_structs);
        query_files
    } else {
        let mut collected = Vec::new();
        for raw in paths {
            let resolved = if raw.is_absolute() {
                raw.clone()
            } else {
                cwd.join(raw)
            };
            if !resolved.exists() {
                return Err(SqlcxError::ConfigInvalid(format!(
                    "SQL path does not exist: {}",
                    resolved.display()
                )));
            }
            if resolved.is_file() {
                collected.push(std::fs::canonicalize(&resolved).unwrap_or(resolved));
            } else if resolved.is_dir() {
                let canon = std::fs::canonicalize(&resolved).unwrap_or(resolved);
                collected.extend(collect_sql_files(&canon, &[])?);
            }
        }
        collected.sort();
        collected.dedup();
        collected
    };

    let cwd_canon = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let mut results = Vec::with_capacity(target_files.len());
    let mut changed_files = 0usize;

    for file_path in &target_files {
        let original = std::fs::read_to_string(file_path)?;
        let formatted = format_sql_file(&original);
        let changed = formatted != original;
        if changed {
            changed_files += 1;
            if !check {
                std::fs::write(file_path, &formatted)?;
            }
        }
        let rel = display_relative_path(&cwd_canon, &file_path.to_string_lossy());
        results.push(FormatFileResult { path: rel, changed });
    }

    Ok(FormatReport {
        check,
        checked_files: results.len(),
        changed_files,
        files: results,
    })
}

/// Compare two SQL schema paths (files or directories) completely offline and
/// produce a deterministic [`SchemaDiff`] and migration plan.
pub fn diff_schema_paths(
    from: &Path,
    to: &Path,
    parser_override: Option<&str>,
    cwd: &Path,
) -> sqlcx_core::error::Result<SchemaDiff> {
    let parser_name = match parser_override {
        Some(p) => p.to_string(),
        None => load_config(cwd)
            .ok()
            .map(|c| c.parser)
            .unwrap_or_else(|| "postgres".to_string()),
    };

    let from_path = if from.is_absolute() {
        from.to_path_buf()
    } else {
        cwd.join(from)
    };
    let to_path = if to.is_absolute() {
        to.to_path_buf()
    } else {
        cwd.join(to)
    };

    let from_sql = load_schema_sql_from_path(&from_path)?;
    let to_sql = load_schema_sql_from_path(&to_path)?;
    diff_schema_sql(&parser_name, &from_sql, &to_sql)
}

pub fn run_pipeline_with_mode(mode: PipelineMode) -> sqlcx_core::error::Result<()> {
    let cwd = std::env::current_dir()?;
    let loaded = load_and_validate_project(&cwd, mode == PipelineMode::Generate, true)?;
    let target_count = loaded.target_summaries.len();

    match mode {
        PipelineMode::Generate => {
            for (out_dir, files) in loaded.outputs_by_dir {
                std::fs::create_dir_all(&out_dir)?;
                sync_generated_files(&out_dir, &files)?;
                for file in files {
                    let dest = out_dir.join(&file.path);
                    if let Some(parent) = dest.parent() {
                        std::fs::create_dir_all(parent)?;
                    }
                    eprintln!("Writing {}", dest.display());
                    std::fs::write(&dest, &file.content)?;
                }
            }
            eprintln!("Done.");
        }
        PipelineMode::DryRun => {
            for (out_dir, files) in &loaded.outputs_by_dir {
                for file in files {
                    let dest = out_dir.join(&file.path);
                    eprintln!(
                        "Dry run: would write {} ({} bytes)",
                        dest.display(),
                        file.content.len()
                    );
                }
            }
            eprintln!(
                "Dry run passed: {} tables, {} queries, {} enums, {} targets, {} files (no files written)",
                loaded.ir.tables.len(),
                loaded.ir.queries.len(),
                loaded.ir.enums.len(),
                target_count,
                loaded.total_files
            );
        }
        PipelineMode::Check => {
            eprintln!(
                "Check passed: {} tables, {} queries, {} enums, {} targets, {} files validated",
                loaded.ir.tables.len(),
                loaded.ir.queries.len(),
                loaded.ir.enums.len(),
                target_count,
                loaded.total_files
            );
        }
    }

    Ok(())
}

type ValidatedTarget = (
    TargetConfig,
    TargetConfig,
    Box<dyn sqlcx_core::generator::LanguagePlugin>,
);

fn validate_config(config: &SqlcxConfig) -> sqlcx_core::error::Result<()> {
    if config.sql.trim().is_empty() {
        return Err(SqlcxError::ConfigInvalid(
            "config field `sql` must not be empty".to_string(),
        ));
    }
    if config.targets.is_empty() {
        return Err(SqlcxError::ConfigInvalid(
            "no targets configured: add at least one [[targets]] entry".to_string(),
        ));
    }
    for (idx, target) in config.targets.iter().enumerate() {
        if target.out.trim().is_empty() {
            return Err(SqlcxError::ConfigInvalid(format!(
                "target #{idx} ({}) has an empty `out` directory",
                target.language
            )));
        }
    }
    Ok(())
}

fn validate_ir(ir: &SqlcxIR) -> sqlcx_core::error::Result<()> {
    let mut seen_tables: BTreeSet<String> = BTreeSet::new();
    for table in &ir.tables {
        let key = table.name.to_lowercase();
        if !seen_tables.insert(key) {
            return Err(SqlcxError::ConfigInvalid(format!(
                "duplicate table definition `{}` across schema files",
                table.name
            )));
        }
    }

    let mut seen_enums: BTreeSet<String> = BTreeSet::new();
    for enum_def in &ir.enums {
        let key = enum_def.name.to_lowercase();
        if !seen_enums.insert(key) {
            return Err(SqlcxError::ConfigInvalid(format!(
                "duplicate enum definition `{}` across schema files",
                enum_def.name
            )));
        }
    }

    let mut seen_queries: HashMap<String, (&str, &str)> = HashMap::new();
    for query in &ir.queries {
        let normalized = pascal_case(&query.name).to_lowercase();
        if let Some((prev_name, prev_file)) = seen_queries.get(&normalized) {
            let msg = if *prev_file == query.source_file {
                format!(
                    "duplicate query name `{}` (conflicts with `{}`) in `{}`",
                    query.name, prev_name, query.source_file
                )
            } else {
                format!(
                    "duplicate query name `{}` in `{}` conflicts with `{}` in `{}`",
                    query.name, query.source_file, prev_name, prev_file
                )
            };
            return Err(SqlcxError::ConfigInvalid(msg));
        }
        seen_queries.insert(
            normalized,
            (query.name.as_str(), query.source_file.as_str()),
        );
    }

    Ok(())
}

fn validate_targets(config: &SqlcxConfig) -> sqlcx_core::error::Result<Vec<ValidatedTarget>> {
    let mut validated = Vec::with_capacity(config.targets.len());
    for target in &config.targets {
        let mut merged_target = target.clone();
        for (k, v) in &config.overrides {
            merged_target
                .overrides
                .entry(k.clone())
                .or_insert(v.clone());
        }
        let plugin = resolve_language(
            &merged_target.language,
            &merged_target.schema,
            &merged_target.driver,
        )?;
        validated.push((target.clone(), merged_target, plugin));
    }
    Ok(validated)
}

#[derive(Serialize, Deserialize, Default)]
struct OutputManifest {
    files: Vec<String>,
}

fn is_safe_relative_path(path: &str) -> bool {
    let p = Path::new(path);
    if p.is_absolute() {
        return false;
    }
    let mut has_normal = false;
    for comp in p.components() {
        match comp {
            Component::Normal(_) => has_normal = true,
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return false,
        }
    }
    has_normal
}

fn sync_generated_files(
    out_dir: &Path,
    files: &[sqlcx_core::generator::GeneratedFile],
) -> sqlcx_core::error::Result<()> {
    let manifest_path = out_dir.join(".sqlcx-manifest.json");
    let previous = if manifest_path.exists() {
        serde_json::from_str::<OutputManifest>(&std::fs::read_to_string(&manifest_path)?)
            .unwrap_or_default()
    } else {
        OutputManifest::default()
    };

    let current: BTreeSet<String> = files.iter().map(|file| file.path.clone()).collect();

    for stale in previous.files {
        if !current.contains(&stale) && is_safe_relative_path(&stale) {
            let stale_path = out_dir.join(&stale);
            if stale_path.exists() {
                std::fs::remove_file(&stale_path)?;
            }
        }
    }

    let manifest = OutputManifest {
        files: current.into_iter().collect(),
    };
    std::fs::write(&manifest_path, serde_json::to_string_pretty(&manifest)?)?;
    Ok(())
}

fn resolve_path(base: &Path, s: &str) -> PathBuf {
    let p = PathBuf::from(s);
    if p.is_absolute() { p } else { base.join(p) }
}

/// Lexically normalize `.` and `..` components so equivalent paths such as
/// `./shared` and `shared` compare equal even before directories exist on disk.
fn normalize_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    normalized.push(comp.as_os_str());
                }
            }
            _ => normalized.push(comp.as_os_str()),
        }
    }
    normalized
}

fn has_non_comment_sql(sql: &str) -> bool {
    sql.lines().any(|line| {
        let trimmed = line.trim();
        !trimmed.is_empty() && !trimmed.starts_with("--")
    })
}

fn collect_sql_files(
    sql_dir: &Path,
    excluded_dirs: &[PathBuf],
) -> sqlcx_core::error::Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    collect_sql_files_recursive(sql_dir, excluded_dirs, &mut paths)?;
    paths.sort();
    Ok(paths)
}

fn collect_sql_files_recursive(
    dir: &Path,
    excluded_dirs: &[PathBuf],
    out: &mut Vec<PathBuf>,
) -> sqlcx_core::error::Result<()> {
    let canon = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    if excluded_dirs.contains(&canon) {
        return Ok(());
    }

    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            collect_sql_files_recursive(&path, excluded_dirs, out)?;
        } else if path.is_file()
            && path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("sql"))
        {
            out.push(path);
        }
    }
    Ok(())
}

fn partition_sql_files(queries_dir: &Path, files: &[SqlFile]) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let mut schema = Vec::new();
    let mut queries = Vec::new();
    for f in files {
        let p = PathBuf::from(&f.path);
        let is_in_queries_dir = p.starts_with(queries_dir);
        let has_name_annotation = f.content.contains("-- name:");
        if is_in_queries_dir || has_name_annotation {
            queries.push(p);
        } else {
            schema.push(p);
        }
    }
    (schema, queries)
}

fn build_ir(
    parser_name: &str,
    schema_files: &[PathBuf],
    query_files: &[PathBuf],
) -> sqlcx_core::error::Result<SqlcxIR> {
    let parser = resolve_parser(parser_name)?;

    let mut combined_schema = String::new();
    for path in schema_files {
        let sql = std::fs::read_to_string(path)?;
        if !combined_schema.is_empty() {
            combined_schema.push_str("\n\n");
        }
        combined_schema.push_str(&sql);
    }

    let (all_tables, all_enums) = if combined_schema.is_empty() {
        (Vec::new(), Vec::new())
    } else {
        parser.parse_schema(&combined_schema)?
    };

    let mut all_queries = Vec::new();
    for path in query_files {
        let sql = std::fs::read_to_string(path)?;
        let source = path.to_string_lossy().into_owned();
        let queries = parser.parse_queries(&sql, &all_tables, &all_enums, &source)?;
        if queries.is_empty() && has_non_comment_sql(&sql) {
            return Err(SqlcxError::MissingAnnotation { file: source });
        }
        all_queries.extend(queries);
    }

    Ok(SqlcxIR {
        tables: all_tables,
        queries: all_queries,
        enums: all_enums,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_relative_path_rejects_traversal_and_absolute() {
        assert!(is_safe_relative_path("schema.ts"));
        assert!(is_safe_relative_path("sub/users.queries.ts"));
        assert!(!is_safe_relative_path("../escape.ts"));
        assert!(!is_safe_relative_path("a/../../escape.ts"));
        assert!(!is_safe_relative_path("/etc/passwd"));
        assert!(!is_safe_relative_path(""));
        assert!(!is_safe_relative_path("."));
    }

    #[test]
    fn normalize_path_collapses_curdir_and_parentdir() {
        assert_eq!(
            normalize_path(Path::new("/work/./shared")),
            normalize_path(Path::new("/work/shared"))
        );
        assert_eq!(
            normalize_path(Path::new("/work/a/../shared")),
            PathBuf::from("/work/shared")
        );
    }
}
