//! Unified `awaken.eval.v1` evaluation core shared by offline CLI runs and
//! future ADR-0068 online optimization orchestration.
//!
//! All modules here are pure library components:
//! - [`schema`]: versioned Suite, Manifest, Observation, and Report contracts;
//! - [`oracle`]: built-in deterministic declarative Oracle evaluators;
//! - [`scorer`]: FPAR, Wilson 95% CI, Hard-Positive FPR, conditional rates,
//!   infrastructure failure isolation, report comparison, and Markdown export;
//! - [`seal`]: out-of-repo triple-hash sealed-holdout locking & verification;
//! - [`human_review`]: dual-reviewer blind audit templates, disagreement check,
//!   and offline HTML review rendering;
//! - [`budget`]: hard model-call/token budget enforcement & atomic checkpoints;
//! - [`export`]: OpenTelemetry `gen_ai.evaluation.result` and Inspect AI
//!   `EvalLog` v2 exporters.

pub mod budget;
pub mod export;
pub mod human_review;
pub mod optimize;
pub mod oracle;
pub mod schema;
pub mod scorer;
pub mod seal;
