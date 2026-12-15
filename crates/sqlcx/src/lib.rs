//! sqlcx CLI library
//!
//! Exposes the codegen pipeline so callers other than the CLI binary
//! (e.g. integration tests, future watch mode, embedded uses) can run
//! generation without shelling out.

pub mod pipeline;

pub use pipeline::{
    InspectQuerySignature, InspectReport, InspectSummary, InspectTargetSummary, PipelineMode,
    diff_schema_paths, inspect_project, run_pipeline, run_pipeline_with_mode,
};
