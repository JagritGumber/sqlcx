//! sqlcx CLI library
//!
//! Exposes the codegen pipeline so callers other than the CLI binary
//! (e.g. integration tests, future watch mode, embedded uses) can run
//! generation without shelling out.

pub mod pipeline;

pub use pipeline::{
    CommandBreakdown, InspectQuerySignature, InspectReport, InspectSummary, InspectTargetSummary,
    PipelineMode, StatsReport, StatsSummary, TargetStats, diff_schema_paths, format_sql_paths,
    graph_project, inspect_project, lint_project, run_pipeline, run_pipeline_with_mode,
    stats_project,
};
