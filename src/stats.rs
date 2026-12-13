//! Statistics: quantiles and a deterministic bootstrap.
//!
//! The question a CI gate has to answer is "did this metric really get worse,
//! or is this run-to-run noise?". With 30-100 traces per suite, a naive
//! `p95_new > p95_old * 1.15` flips on noise all the time.
//!
//! The bootstrap answers it without assuming any distribution shape:
//! resample each run with replacement many times, recompute the statistic on
//! every resample, and look at the spread of the resulting deltas. If 95% of
//! resampled deltas sit above zero, the shift is unlikely to be noise.

use serde::{Deserialize, Serialize};

/// Which summary of a sample to compare.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Statistic {
    Mean,
    P50,
    P95,
    P99,
}

impl Statistic {
    pub fn label(self) -> &'static str {
        match self {
            Statistic::Mean => "mean",
            Statistic::P50 => "p50",
            Statistic::P95 => "p95",
            Statistic::P99 => "p99",
        }
    }

    /// Tail statistics need more samples before they mean anything.
    pub fn is_tail(self) -> bool {
        matches!(self, Statistic::P95 | Statistic::P99)
    }

    /// Compute the statistic. `buf` is scratch space reused across calls so
    /// the bootstrap loop doesn't allocate on every iteration.
    pub fn compute(self, values: &[f64], buf: &mut Vec<f64>) -> f64 {
        match self {
            Statistic::Mean => mean(values),
            Statistic::P50 | Statistic::P95 | Statistic::P99 => {
                buf.clear();
                buf.extend_from_slice(values);
                buf.sort_by(|a, b| a.total_cmp(b));
                let q = match self {
                    Statistic::P50 => 0.50,
                    Statistic::P95 => 0.95,
                    _ => 0.99,
                };
                quantile_sorted(buf, q)
            }
        }
    }
}

pub fn mean(values: &[f64]) -> f64 {
    if values.is_empty() {
        return f64::NAN;
    }
    values.iter().sum::<f64>() / values.len() as f64
}

/// Quantile with linear interpolation between closest ranks (the same
/// definition as numpy's default and R's type 7).
pub fn quantile_sorted(sorted: &[f64], q: f64) -> f64 {
    match sorted.len() {
        0 => f64::NAN,
        1 => sorted[0],
        n => {
            let pos = q.clamp(0.0, 1.0) * (n - 1) as f64;
            let lo = pos.floor() as usize;
            let hi = pos.ceil() as usize;
            let frac = pos - lo as f64;
            sorted[lo] + (sorted[hi] - sorted[lo]) * frac
        }
    }
}

/// SplitMix64: a tiny, fast, well-understood PRNG. We implement it ourselves
/// so results are bit-for-bit reproducible forever, independent of any
/// external crate changing its algorithm between versions. Same inputs, same
/// seed, same verdict: a CI gate must never be flaky on its own.
pub struct SplitMix64(u64);

impl SplitMix64 {
    pub fn new(seed: u64) -> Self {
        SplitMix64(seed)
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform index in `0..n`. Uses the multiply-shift trick, whose bias is
    /// negligible for the sample sizes we deal with.
    pub fn index(&mut self, n: usize) -> usize {
        ((self.next_u64() as u128 * n as u128) >> 64) as usize
    }
}

/// How a delta is expressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeltaKind {
    /// (candidate - baseline) / baseline. Used for tokens, steps, latency.
    Relative,
    /// candidate - baseline. Used for rates, where the baseline is often 0.
    Absolute,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BootstrapResult {
    pub baseline: f64,
    pub candidate: f64,
    /// Point estimate of the delta, from the original (not resampled) data.
    pub delta: f64,
    /// Lower and upper bound of the confidence interval for the delta.
    pub ci_low: f64,
    pub ci_high: f64,
}

pub struct BootstrapConfig {
    pub resamples: usize,
    pub confidence: f64,
    pub seed: u64,
}

fn delta_of(kind: DeltaKind, base: f64, cand: f64) -> f64 {
    match kind {
        DeltaKind::Absolute => cand - base,
        DeltaKind::Relative => {
            if base == 0.0 {
                // 0 -> 0 is no change; 0 -> anything else is "infinitely"
                // worse, which we cap so the numbers stay printable.
                if cand == 0.0 {
                    0.0
                } else {
                    cand.signum() * 10.0
                }
            } else {
                (cand - base) / base
            }
        }
    }
}

/// Percentile bootstrap CI for the change in `stat` between two independent
/// samples. Both inputs must be non-empty.
pub fn bootstrap_delta(
    base: &[f64],
    cand: &[f64],
    stat: Statistic,
    kind: DeltaKind,
    cfg: &BootstrapConfig,
) -> BootstrapResult {
    assert!(!base.is_empty() && !cand.is_empty());
    let mut buf = Vec::with_capacity(base.len().max(cand.len()));
    let b0 = stat.compute(base, &mut buf);
    let c0 = stat.compute(cand, &mut buf);

    let mut rng = SplitMix64::new(cfg.seed);
    let mut rb = vec![0.0; base.len()];
    let mut rc = vec![0.0; cand.len()];
    let mut deltas = Vec::with_capacity(cfg.resamples);
    for _ in 0..cfg.resamples {
        for x in rb.iter_mut() {
            *x = base[rng.index(base.len())];
        }
        for x in rc.iter_mut() {
            *x = cand[rng.index(cand.len())];
        }
        let b = stat.compute(&rb, &mut buf);
        let c = stat.compute(&rc, &mut buf);
        deltas.push(delta_of(kind, b, c));
    }
    deltas.sort_by(|a, b| a.total_cmp(b));
    let alpha = 1.0 - cfg.confidence;
    BootstrapResult {
        baseline: b0,
        candidate: c0,
        delta: delta_of(kind, b0, c0),
        ci_low: quantile_sorted(&deltas, alpha / 2.0),
        ci_high: quantile_sorted(&deltas, 1.0 - alpha / 2.0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> BootstrapConfig {
        BootstrapConfig {
            resamples: 2000,
            confidence: 0.95,
            seed: 7,
        }
    }

    /// Deterministic pseudo-random sample around `center` with some spread.
    fn sample(n: usize, center: f64, seed: u64) -> Vec<f64> {
        let mut r = SplitMix64::new(seed);
        (0..n)
            .map(|_| center * (0.8 + 0.4 * (r.next_u64() as f64 / u64::MAX as f64)))
            .collect()
    }

    #[test]
    fn quantiles_match_numpy_linear() {
        let v = [1.0, 2.0, 3.0, 4.0];
        assert_eq!(quantile_sorted(&v, 0.5), 2.5);
        assert!((quantile_sorted(&v, 0.95) - 3.85).abs() < 1e-12);
        assert_eq!(quantile_sorted(&[5.0], 0.99), 5.0);
        assert!(quantile_sorted(&[], 0.5).is_nan());
    }

    #[test]
    fn bootstrap_is_deterministic() {
        let a = sample(40, 100.0, 1);
        let b = sample(40, 110.0, 2);
        let r1 = bootstrap_delta(&a, &b, Statistic::P50, DeltaKind::Relative, &cfg());
        let r2 = bootstrap_delta(&a, &b, Statistic::P50, DeltaKind::Relative, &cfg());
        assert_eq!(r1, r2);
    }

    #[test]
    fn same_distribution_ci_contains_zero() {
        let a = sample(60, 1000.0, 11);
        let b = sample(60, 1000.0, 12);
        for stat in [Statistic::Mean, Statistic::P50, Statistic::P95] {
            let r = bootstrap_delta(&a, &b, stat, DeltaKind::Relative, &cfg());
            assert!(r.ci_low < 0.0 && r.ci_high > 0.0, "{stat:?}: {r:?}");
        }
    }

    #[test]
    fn clear_shift_is_detected() {
        let a = sample(60, 1000.0, 21);
        let b = sample(60, 1400.0, 22);
        let r = bootstrap_delta(&a, &b, Statistic::Mean, DeltaKind::Relative, &cfg());
        assert!(r.delta > 0.3 && r.ci_low > 0.2, "{r:?}");
    }

    #[test]
    fn absolute_delta_for_rates() {
        let a = vec![0.0; 50];
        let mut b = vec![0.0; 40];
        b.extend(vec![1.0; 10]);
        let r = bootstrap_delta(&a, &b, Statistic::Mean, DeltaKind::Absolute, &cfg());
        assert!((r.delta - 0.2).abs() < 1e-12);
        assert!(r.ci_low > 0.0);
    }

    #[test]
    fn index_stays_in_range() {
        let mut r = SplitMix64::new(0);
        for n in [1, 2, 3, 17, 1000] {
            for _ in 0..1000 {
                assert!(r.index(n) < n);
            }
        }
    }
}
