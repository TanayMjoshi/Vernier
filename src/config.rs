//! `vernier.toml`: what to gate on and how strict to be.
//!
//! Every field has a default, so an empty file (or no file) is valid. The
//! defaults follow one principle: only *fail* CI on signals that are close to
//! deterministic (tokens, step counts, error rate, tool loops). Latency
//! against live model APIs swings a lot between CI runs, and a burst of
//! failed calls is often a provider outage, so latency and retry storms only
//! warn.

use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::stats::Statistic;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// A regression fails the gate (non-zero exit).
    Fail,
    /// A regression is reported but does not fail the gate.
    Warn,
    /// Not evaluated.
    Off,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub gate: GateConfig,
    pub metrics: MetricsConfig,
    pub detectors: DetectorsConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GateConfig {
    /// Minimum traces per run before mean/p50 are compared.
    pub min_samples: usize,
    /// Minimum traces per run before p95/p99 are compared.
    pub min_samples_tail: usize,
    /// Bootstrap resamples. 2000 is plenty for a 95% interval.
    pub resamples: usize,
    pub confidence: f64,
    pub seed: u64,
    /// Treat "not enough samples" as a failure instead of a warning.
    pub strict: bool,
}

impl Default for GateConfig {
    fn default() -> Self {
        GateConfig {
            min_samples: 20,
            min_samples_tail: 50,
            resamples: 2000,
            confidence: 0.95,
            seed: 407_704_133_357,
            strict: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MetricConfig {
    pub mode: Mode,
    pub stats: Vec<Statistic>,
    /// Allowed increase before flagging. Relative (0.15 = +15%) for most
    /// metrics; absolute (0.05 = +5 percentage points) for `error_rate`.
    pub tolerance: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MetricsConfig {
    pub tokens_per_trace: MetricConfig,
    pub steps_per_trace: MetricConfig,
    pub error_rate: MetricConfig,
    pub duration_ms: MetricConfig,
    pub ttft_ms: MetricConfig,
}

impl Default for MetricsConfig {
    fn default() -> Self {
        use Statistic::*;
        let m = |mode, stats: &[Statistic], tolerance| MetricConfig {
            mode,
            stats: stats.to_vec(),
            tolerance,
        };
        MetricsConfig {
            tokens_per_trace: m(Mode::Fail, &[Mean, P50, P95], 0.15),
            steps_per_trace: m(Mode::Fail, &[Mean, P95], 0.20),
            error_rate: m(Mode::Fail, &[Mean], 0.05),
            duration_ms: m(Mode::Warn, &[P50, P95], 0.25),
            ttft_ms: m(Mode::Warn, &[P50, P95], 0.25),
        }
    }
}

impl Default for MetricConfig {
    fn default() -> Self {
        MetricConfig {
            mode: Mode::Fail,
            stats: vec![Statistic::Mean],
            tolerance: 0.15,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DetectorsConfig {
    pub tool_loop: ToolLoopConfig,
    pub retry_storm: RetryStormConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ToolLoopConfig {
    pub mode: Mode,
    /// Flag the same tool called with the same arguments this many times in a row.
    pub min_repeats: usize,
    /// Flag A→B→A→B oscillation repeated this many full cycles. 0 disables.
    pub min_ping_pong_cycles: usize,
}

impl Default for ToolLoopConfig {
    fn default() -> Self {
        ToolLoopConfig {
            mode: Mode::Fail,
            min_repeats: 3,
            min_ping_pong_cycles: 2,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RetryStormConfig {
    pub mode: Mode,
    /// Flag this many failing calls in a row to the same model or tool under
    /// one parent span. Values below 2 disable the detector.
    pub min_failures: usize,
}

impl Default for RetryStormConfig {
    fn default() -> Self {
        RetryStormConfig {
            // Warn, not fail: against live APIs a burst of failures is often
            // a provider rate limit or outage rather than something the code
            // under test did, so it follows the same rule as latency.
            mode: Mode::Warn,
            min_failures: 3,
        }
    }
}

impl Config {
    /// Load from a path. A missing file is an error only if the user named it.
    pub fn load(path: Option<&Path>) -> Result<Config> {
        let default_path = Path::new("vernier.toml");
        let (path, explicit) = match path {
            Some(p) => (p, true),
            None => (default_path, false),
        };
        if !path.exists() {
            if explicit {
                anyhow::bail!("config file {} not found", path.display());
            }
            return Ok(Config::default());
        }
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        Self::parse(&text).with_context(|| format!("parsing {}", path.display()))
    }

    pub fn parse(text: &str) -> Result<Config> {
        Ok(toml::from_str(text)?)
    }
}

/// Default config written by `vernier init`, with every knob explained.
pub const DEFAULT_TOML: &str = include_str!("../vernier.example.toml");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_config_uses_defaults() {
        let c = Config::parse("").unwrap();
        assert_eq!(c.gate.min_samples, 20);
        assert_eq!(c.metrics.duration_ms.mode, Mode::Warn);
        assert_eq!(c.metrics.tokens_per_trace.mode, Mode::Fail);
        assert_eq!(c.detectors.retry_storm.mode, Mode::Warn);
        assert_eq!(c.detectors.retry_storm.min_failures, 3);
    }

    #[test]
    fn retry_storm_threshold_and_mode_are_configurable() {
        let c = Config::parse(
            r#"
            [detectors.retry_storm]
            min_failures = 5
            "#,
        )
        .unwrap();
        assert_eq!(c.detectors.retry_storm.min_failures, 5);
        assert_eq!(c.detectors.retry_storm.mode, Mode::Warn, "default kept");

        let c = Config::parse("[detectors.retry_storm]\nmode = \"fail\"").unwrap();
        assert_eq!(c.detectors.retry_storm.mode, Mode::Fail);
        assert_eq!(c.detectors.retry_storm.min_failures, 3, "default kept");

        assert!(Config::parse("[detectors.retry_storm]\nmin_failure = 5").is_err());
    }

    #[test]
    fn partial_override_keeps_other_defaults() {
        let c = Config::parse(
            r#"
            [metrics.tokens_per_trace]
            tolerance = 0.3
            [detectors.tool_loop]
            min_repeats = 5
            "#,
        )
        .unwrap();
        assert_eq!(c.metrics.tokens_per_trace.tolerance, 0.3);
        assert_eq!(c.metrics.tokens_per_trace.mode, Mode::Fail);
        assert_eq!(c.detectors.tool_loop.min_repeats, 5);
        assert_eq!(c.detectors.tool_loop.min_ping_pong_cycles, 2);
    }

    #[test]
    fn typos_are_rejected() {
        assert!(Config::parse("[gate]\nmin_sample = 3").is_err());
    }

    #[test]
    fn shipped_example_parses_to_defaults() {
        let c = Config::parse(DEFAULT_TOML).unwrap();
        let d = Config::default();
        assert_eq!(c.gate.min_samples, d.gate.min_samples);
        assert_eq!(
            c.metrics.steps_per_trace.tolerance,
            d.metrics.steps_per_trace.tolerance
        );
        assert_eq!(
            c.detectors.tool_loop.min_repeats,
            d.detectors.tool_loop.min_repeats
        );
        assert_eq!(c.detectors.retry_storm.mode, d.detectors.retry_storm.mode);
        assert_eq!(
            c.detectors.retry_storm.min_failures,
            d.detectors.retry_storm.min_failures
        );
    }
}
