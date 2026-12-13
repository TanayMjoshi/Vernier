//! Vernier: catch agent behaviour regressions in CI from plain OpenTelemetry traces.
//!
//! Data flows through the modules in this order:
//!
//! ```text
//! child process --OTLP/HTTP--> ingest --> normalize --> storage (Parquet run file)
//!                                                            |
//!                         report <-- gate <-- stats + detectors <-- trace (per-trace summaries)
//! ```

pub mod config;
pub mod detectors;
pub mod gate;
pub mod ingest;
pub mod normalize;
pub mod report;
pub mod runner;
pub mod span;
pub mod stats;
pub mod storage;
pub mod trace;
