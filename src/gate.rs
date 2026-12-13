//! Compare a candidate run against a baseline and decide pass / fail.

use crate::config::{Config, MetricConfig, Mode};
use crate::detectors::{LoopFinding, detect_tool_loop};
use crate::span::NormalizedSpan;
use crate::stats::{BootstrapConfig, DeltaKind, Statistic, bootstrap_delta};
use crate::trace::{TraceSummary, summarize};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Pass,
    /// Got worse beyond tolerance, and the CI excludes zero.
    Regressed,
    /// Got better beyond tolerance, and the CI excludes zero.
    Improved,
    /// Too few traces on one side to say anything.
    InsufficientSamples,
    /// The data doesn't exist in these runs (e.g. TTFT without streaming).
    NotAvailable,
}

#[derive(Debug, Clone)]
pub struct MetricResult {
    pub metric: &'static str,
    pub stat: Statistic,
    pub mode: Mode,
    pub delta_kind: DeltaKind,
    pub tolerance: f64,
    pub n_base: usize,
    pub n_cand: usize,
    pub baseline: Option<f64>,
    pub candidate: Option<f64>,
    pub delta: Option<f64>,
    pub ci: Option<(f64, f64)>,
    pub status: Status,
    pub note: Option<String>,
}

#[derive(Debug, Clone)]
pub struct LoopResult {
    pub mode: Mode,
    pub base_flagged: usize,
    pub base_total: usize,
    pub cand_flagged: usize,
    pub cand_total: usize,
    pub findings: Vec<LoopFinding>,
    pub status: Status,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Verdict {
    Pass,
    Warn,
    Fail,
}

#[derive(Debug, Clone)]
pub struct GateReport {
    pub base_traces: usize,
    pub cand_traces: usize,
    pub metrics: Vec<MetricResult>,
    pub tool_loop: Option<LoopResult>,
    pub verdict: Verdict,
}

/// Which way of extracting one number per sample a metric uses.
struct MetricDef<'a> {
    name: &'static str,
    cfg: &'a MetricConfig,
    delta_kind: DeltaKind,
    base: Vec<f64>,
    cand: Vec<f64>,
    /// Explanation shown when neither run has data for this metric.
    missing_note: &'static str,
}

pub fn evaluate(
    base_spans: &[NormalizedSpan],
    cand_spans: &[NormalizedSpan],
    cfg: &Config,
) -> GateReport {
    let base = summarize(base_spans);
    let cand = summarize(cand_spans);

    let per_trace = |ts: &[TraceSummary], f: &dyn Fn(&TraceSummary) -> f64| -> Vec<f64> {
        ts.iter().map(f).collect()
    };
    let ttfts = |ts: &[TraceSummary]| -> Vec<f64> {
        ts.iter()
            .flat_map(|t| t.ttfts_ns.iter().map(|ns| *ns as f64 / 1e6))
            .collect()
    };
    let m = &cfg.metrics;
    let defs = vec![
        MetricDef {
            name: "tokens_per_trace",
            cfg: &m.tokens_per_trace,
            delta_kind: DeltaKind::Relative,
            base: per_trace(&base, &|t| t.tokens as f64),
            cand: per_trace(&cand, &|t| t.tokens as f64),
            missing_note: "no traces",
        },
        MetricDef {
            name: "steps_per_trace",
            cfg: &m.steps_per_trace,
            delta_kind: DeltaKind::Relative,
            base: per_trace(&base, &|t| t.steps() as f64),
            cand: per_trace(&cand, &|t| t.steps() as f64),
            missing_note: "no traces",
        },
        MetricDef {
            name: "error_rate",
            cfg: &m.error_rate,
            delta_kind: DeltaKind::Absolute,
            base: per_trace(&base, &|t| t.has_error as u8 as f64),
            cand: per_trace(&cand, &|t| t.has_error as u8 as f64),
            missing_note: "no traces",
        },
        MetricDef {
            name: "duration_ms",
            cfg: &m.duration_ms,
            delta_kind: DeltaKind::Relative,
            base: per_trace(&base, &|t| t.duration_ns as f64 / 1e6),
            cand: per_trace(&cand, &|t| t.duration_ns as f64 / 1e6),
            missing_note: "no traces",
        },
        MetricDef {
            name: "ttft_ms",
            cfg: &m.ttft_ms,
            delta_kind: DeltaKind::Relative,
            base: ttfts(&base),
            cand: ttfts(&cand),
            missing_note: "N/A (non-streaming spans); see duration_ms",
        },
    ];

    let mut metrics = Vec::new();
    for def in &defs {
        if def.cfg.mode == Mode::Off {
            continue;
        }
        for &stat in &def.cfg.stats {
            metrics.push(evaluate_metric(def, stat, cfg));
        }
    }

    let tool_loop = (cfg.detectors.tool_loop.mode != Mode::Off).then(|| {
        let lc = &cfg.detectors.tool_loop;
        let base_flagged = base
            .iter()
            .filter(|t| detect_tool_loop(t, lc).is_some())
            .count();
        let findings: Vec<LoopFinding> = cand
            .iter()
            .filter_map(|t| detect_tool_loop(t, lc))
            .collect();
        // A loop rate that was already in the baseline (say, a tool that
        // legitimately polls) shouldn't fail every future PR. Only flag when
        // the candidate loops in a larger share of traces than the baseline.
        let base_rate = base_flagged as f64 / base.len().max(1) as f64;
        let cand_rate = findings.len() as f64 / cand.len().max(1) as f64;
        let status = if !findings.is_empty() && cand_rate > base_rate {
            Status::Regressed
        } else {
            Status::Pass
        };
        LoopResult {
            mode: lc.mode,
            base_flagged,
            base_total: base.len(),
            cand_flagged: findings.len(),
            cand_total: cand.len(),
            findings,
            status,
        }
    });

    let verdict = verdict(&metrics, tool_loop.as_ref(), cfg.gate.strict);
    GateReport {
        base_traces: base.len(),
        cand_traces: cand.len(),
        metrics,
        tool_loop,
        verdict,
    }
}

fn evaluate_metric(def: &MetricDef, stat: Statistic, cfg: &Config) -> MetricResult {
    let mut r = MetricResult {
        metric: def.name,
        stat,
        mode: def.cfg.mode,
        delta_kind: def.delta_kind,
        tolerance: def.cfg.tolerance,
        n_base: def.base.len(),
        n_cand: def.cand.len(),
        baseline: None,
        candidate: None,
        delta: None,
        ci: None,
        status: Status::Pass,
        note: None,
    };
    if def.base.is_empty() && def.cand.is_empty() {
        r.status = Status::NotAvailable;
        r.note = Some(def.missing_note.into());
        return r;
    }
    let needed = if stat.is_tail() {
        cfg.gate.min_samples_tail
    } else {
        cfg.gate.min_samples
    };
    let mut scratch = Vec::new();
    if !def.base.is_empty() {
        r.baseline = Some(stat.compute(&def.base, &mut scratch));
    }
    if !def.cand.is_empty() {
        r.candidate = Some(stat.compute(&def.cand, &mut scratch));
    }
    if def.base.len() < needed || def.cand.len() < needed {
        r.status = Status::InsufficientSamples;
        r.note = Some(format!("need ≥{needed} samples per run"));
        return r;
    }

    let res = bootstrap_delta(
        &def.base,
        &def.cand,
        stat,
        def.delta_kind,
        &BootstrapConfig {
            resamples: cfg.gate.resamples,
            confidence: cfg.gate.confidence,
            // Seed per metric so adding or reordering metrics in the config
            // doesn't change the numbers for the others.
            seed: cfg.gate.seed ^ fnv1a(def.name) ^ fnv1a(stat.label()),
        },
    );
    r.delta = Some(res.delta);
    r.ci = Some((res.ci_low, res.ci_high));
    // Both conditions must hold: the change is big enough to care about, and
    // the interval says it is unlikely to be noise.
    r.status = if res.delta > def.cfg.tolerance && res.ci_low > 0.0 {
        Status::Regressed
    } else if res.delta < -def.cfg.tolerance && res.ci_high < 0.0 {
        Status::Improved
    } else {
        Status::Pass
    };
    r
}

fn verdict(metrics: &[MetricResult], tool_loop: Option<&LoopResult>, strict: bool) -> Verdict {
    let mut v = Verdict::Pass;
    let mut bump = |mode: Mode, status: Status| {
        let level = match (mode, status) {
            (Mode::Fail, Status::Regressed) => Verdict::Fail,
            (Mode::Fail, Status::InsufficientSamples) if strict => Verdict::Fail,
            (Mode::Fail, Status::InsufficientSamples) => Verdict::Warn,
            (Mode::Warn, Status::Regressed) => Verdict::Warn,
            _ => Verdict::Pass,
        };
        v = v.max(level);
    };
    for m in metrics {
        bump(m.mode, m.status);
    }
    if let Some(l) = tool_loop {
        bump(l.mode, l.status);
    }
    v
}

/// FNV-1a: a tiny stable string hash, used only to derive per-metric seeds.
fn fnv1a(s: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::span::SpanKind;
    use crate::span::test_util::span;

    /// `n` traces, each with `llm_calls` LLM spans of `tokens` tokens, with a
    /// little deterministic jitter so the samples aren't all identical.
    fn run(n: u8, llm_calls: u8, tokens: u32, seed: u8) -> Vec<NormalizedSpan> {
        let mut out = Vec::new();
        for t in 0..n {
            for c in 0..llm_calls {
                let mut s = span(t, c, SpanKind::Llm, c as u64 * 100);
                let jitter = (t as u32 * 37 + seed as u32 * 11) % 21;
                s.input_tokens = Some(tokens + jitter * tokens / 100);
                s.output_tokens = Some(10);
                out.push(s);
            }
        }
        out
    }

    fn find<'a>(r: &'a GateReport, metric: &str, stat: Statistic) -> &'a MetricResult {
        r.metrics
            .iter()
            .find(|m| m.metric == metric && m.stat == stat)
            .unwrap()
    }

    #[test]
    fn identical_runs_pass() {
        let r = evaluate(&run(60, 3, 500, 1), &run(60, 3, 500, 1), &Config::default());
        assert_eq!(r.verdict, Verdict::Pass, "{r:#?}");
        assert_eq!(
            find(&r, "ttft_ms", Statistic::P50).status,
            Status::NotAvailable
        );
    }

    #[test]
    fn noisy_but_unchanged_runs_pass() {
        let r = evaluate(&run(60, 3, 500, 1), &run(60, 3, 500, 2), &Config::default());
        assert_eq!(r.verdict, Verdict::Pass, "{r:#?}");
    }

    #[test]
    fn token_bloat_fails() {
        let r = evaluate(&run(60, 3, 500, 1), &run(60, 3, 700, 2), &Config::default());
        assert_eq!(
            find(&r, "tokens_per_trace", Statistic::Mean).status,
            Status::Regressed
        );
        assert_eq!(r.verdict, Verdict::Fail);
    }

    #[test]
    fn extra_steps_fail() {
        let r = evaluate(&run(60, 3, 500, 1), &run(60, 5, 300, 1), &Config::default());
        assert_eq!(
            find(&r, "steps_per_trace", Statistic::Mean).status,
            Status::Regressed
        );
        assert_eq!(r.verdict, Verdict::Fail);
    }

    #[test]
    fn fewer_tokens_is_an_improvement_not_a_failure() {
        let r = evaluate(&run(60, 3, 700, 1), &run(60, 3, 500, 2), &Config::default());
        assert_eq!(
            find(&r, "tokens_per_trace", Statistic::Mean).status,
            Status::Improved
        );
        assert_eq!(r.verdict, Verdict::Pass);
    }

    #[test]
    fn small_suites_warn_instead_of_fail() {
        let r = evaluate(&run(10, 3, 500, 1), &run(10, 3, 900, 2), &Config::default());
        assert_eq!(
            find(&r, "tokens_per_trace", Statistic::Mean).status,
            Status::InsufficientSamples
        );
        assert_eq!(r.verdict, Verdict::Warn);

        let mut strict = Config::default();
        strict.gate.strict = true;
        assert_eq!(
            evaluate(&run(10, 3, 500, 1), &run(10, 3, 900, 2), &strict).verdict,
            Verdict::Fail
        );
    }

    #[test]
    fn p95_needs_more_samples_than_mean() {
        let r = evaluate(&run(30, 3, 500, 1), &run(30, 3, 500, 2), &Config::default());
        assert_eq!(
            find(&r, "tokens_per_trace", Statistic::Mean).status,
            Status::Pass
        );
        assert_eq!(
            find(&r, "tokens_per_trace", Statistic::P95).status,
            Status::InsufficientSamples
        );
    }

    #[test]
    fn new_tool_loop_fails() {
        let base = run(30, 2, 500, 1);
        let mut cand = run(30, 2, 500, 1);
        for i in 0..3u8 {
            let mut s = span(0, 100 + i, SpanKind::Tool, 1000 + i as u64);
            s.tool_name = Some("search".into());
            s.tool_args_hash = Some([7; 8]);
            cand.push(s);
        }
        let r = evaluate(&base, &cand, &Config::default());
        let l = r.tool_loop.as_ref().unwrap();
        assert_eq!((l.base_flagged, l.cand_flagged), (0, 1));
        assert_eq!(l.status, Status::Regressed);
        assert_eq!(r.verdict, Verdict::Fail);
    }
}
