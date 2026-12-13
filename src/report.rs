//! Render a [`GateReport`] for humans: a terminal table and GitHub markdown.

use std::fmt::Write;

use crate::config::Mode;
use crate::gate::{DetectorResult, GateReport, MetricResult, Status, Verdict};
use crate::stats::DeltaKind;

/// How many flagged traces to list per detector before summarizing the rest.
const MAX_FINDINGS_SHOWN: usize = 10;
/// How many tool calls of a looping trace's sequence to print.
const MAX_SEQUENCE_SHOWN: usize = 20;

fn fmt_sequence(seq: &[String]) -> String {
    let mut s = seq
        .iter()
        .take(MAX_SEQUENCE_SHOWN)
        .cloned()
        .collect::<Vec<_>>()
        .join(" → ");
    if seq.len() > MAX_SEQUENCE_SHOWN {
        s.push_str(&format!(" → … ({} more)", seq.len() - MAX_SEQUENCE_SHOWN));
    }
    s
}

fn status_label(status: Status, mode: Mode) -> &'static str {
    match (status, mode) {
        (Status::Regressed, Mode::Warn) => "REGRESSED (warn)",
        (Status::Regressed, _) => "REGRESSED",
        (Status::Improved, _) => "improved",
        (Status::Pass, _) => "ok",
        (Status::InsufficientSamples, _) => "too few samples",
        (Status::NotAvailable, _) => "n/a",
    }
}

fn verdict_label(v: Verdict) -> &'static str {
    match v {
        Verdict::Pass => "PASS",
        Verdict::Warn => "PASS with warnings",
        Verdict::Fail => "FAIL",
    }
}

fn fmt_value(m: &MetricResult, v: Option<f64>) -> String {
    match v {
        None => "-".into(),
        Some(x) if m.delta_kind == DeltaKind::Absolute => format!("{:.1}%", x * 100.0),
        Some(x) if x.abs() >= 100.0 => format!("{x:.0}"),
        Some(x) => format!("{x:.1}"),
    }
}

fn fmt_delta(kind: DeltaKind, d: f64) -> String {
    match kind {
        DeltaKind::Relative => format!("{:+.1}%", d * 100.0),
        DeltaKind::Absolute => format!("{:+.1}pp", d * 100.0),
    }
}

struct Row {
    cells: [String; 7],
}

fn rows(r: &GateReport) -> Vec<Row> {
    r.metrics
        .iter()
        .map(|m| Row {
            cells: [
                m.metric.to_string(),
                m.stat.label().to_string(),
                fmt_value(m, m.baseline),
                fmt_value(m, m.candidate),
                m.delta
                    .map(|d| fmt_delta(m.delta_kind, d))
                    .unwrap_or_else(|| "-".into()),
                m.ci.map(|(lo, hi)| {
                    format!(
                        "[{}, {}]",
                        fmt_delta(m.delta_kind, lo),
                        fmt_delta(m.delta_kind, hi)
                    )
                })
                .unwrap_or_else(|| m.note.clone().unwrap_or_else(|| "-".into())),
                status_label(m.status, m.mode).to_string(),
            ],
        })
        .collect()
}

const HEADERS: [&str; 7] = [
    "metric",
    "stat",
    "baseline",
    "candidate",
    "delta",
    "95% CI",
    "status",
];

pub fn terminal(r: &GateReport) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "\nvernier: baseline {} traces, candidate {} traces\n",
        r.base_traces, r.cand_traces
    );
    let rows = rows(r);
    let mut widths = HEADERS.map(|h| h.chars().count());
    for row in &rows {
        for (w, c) in widths.iter_mut().zip(&row.cells) {
            *w = (*w).max(c.chars().count());
        }
    }
    let line = |cells: &[&str]| {
        let mut s = String::new();
        for (i, c) in cells.iter().enumerate() {
            let pad = widths[i] - c.chars().count();
            s.push_str(c);
            if i + 1 < cells.len() {
                s.push_str(&" ".repeat(pad + 2));
            }
        }
        s
    };
    let _ = writeln!(out, "{}", line(&HEADERS));
    for row in &rows {
        let cells: Vec<&str> = row.cells.iter().map(String::as_str).collect();
        let _ = writeln!(out, "{}", line(&cells));
    }
    if let Some(l) = &r.tool_loop {
        let _ = writeln!(out, "\n{}", detector_summary("tool_loop", "loop", l));
        for f in l.findings.iter().take(MAX_FINDINGS_SHOWN) {
            let _ = writeln!(
                out,
                "  trace {}: {}",
                f.trace_id,
                f.describe().replace('`', "")
            );
            let _ = writeln!(out, "    {}", fmt_sequence(&f.sequence));
        }
        if l.findings.len() > MAX_FINDINGS_SHOWN {
            let _ = writeln!(
                out,
                "  ... and {} more",
                l.findings.len() - MAX_FINDINGS_SHOWN
            );
        }
    }
    if let Some(s) = &r.retry_storm {
        let _ = writeln!(
            out,
            "\n{}",
            detector_summary("retry_storm", RETRY_STORM_VERB, s)
        );
        for f in s.findings.iter().take(MAX_FINDINGS_SHOWN) {
            let _ = writeln!(
                out,
                "  trace {}: {}",
                f.trace_id,
                f.describe().replace('`', "")
            );
        }
        if s.findings.len() > MAX_FINDINGS_SHOWN {
            let _ = writeln!(
                out,
                "  ... and {} more",
                s.findings.len() - MAX_FINDINGS_SHOWN
            );
        }
    }
    let _ = writeln!(out, "\nresult: {}", verdict_label(r.verdict));
    out
}

const RETRY_STORM_VERB: &str = "have a retry storm";

/// The one-line summary every detector gets, e.g.
/// `tool_loop: 2/60 candidate traces loop (baseline 0/60): REGRESSED`.
fn detector_summary<F>(name: &str, verb: &str, d: &DetectorResult<F>) -> String {
    format!(
        "{name}: {}/{} candidate traces {verb} (baseline {}/{}): {}",
        d.cand_flagged,
        d.cand_total,
        d.base_flagged,
        d.base_total,
        status_label(d.status, d.mode)
    )
}

pub fn markdown(r: &GateReport) -> String {
    let icon = match r.verdict {
        Verdict::Pass => "✅",
        Verdict::Warn => "⚠️",
        Verdict::Fail => "❌",
    };
    let mut out = String::new();
    let _ = writeln!(out, "## {icon} Vernier: {}\n", verdict_label(r.verdict));
    let _ = writeln!(
        out,
        "Baseline **{}** traces · candidate **{}** traces\n",
        r.base_traces, r.cand_traces
    );
    let _ = writeln!(
        out,
        "| Metric | Stat | Baseline | Candidate | Δ | 95% CI | Status |"
    );
    let _ = writeln!(out, "|---|---|--:|--:|--:|---|---|");
    for row in rows(r) {
        let [metric, stat, base, cand, delta, ci, status] = row.cells;
        let status = if status.starts_with("REGRESSED") {
            format!("**{status}**")
        } else {
            status
        };
        let _ = writeln!(
            out,
            "| `{metric}` | {stat} | {base} | {cand} | {delta} | {ci} | {status} |"
        );
    }
    if let Some(l) = &r.tool_loop {
        let _ = writeln!(out, "\n**{}**", detector_summary("tool_loop", "loop", l));
        if !l.findings.is_empty() {
            let _ = writeln!(
                out,
                "\n<details><summary>{} looping trace(s)</summary>\n",
                l.findings.len()
            );
            for f in l.findings.iter().take(MAX_FINDINGS_SHOWN) {
                let _ = writeln!(out, "- `{}`: {}", f.trace_id, f.describe());
                let _ = writeln!(out, "  <br>`{}`", fmt_sequence(&f.sequence));
            }
            if l.findings.len() > MAX_FINDINGS_SHOWN {
                let _ = writeln!(
                    out,
                    "- ... and {} more",
                    l.findings.len() - MAX_FINDINGS_SHOWN
                );
            }
            let _ = writeln!(out, "\n</details>");
        }
    }
    if let Some(s) = &r.retry_storm {
        let summary = detector_summary("retry_storm", RETRY_STORM_VERB, s);
        let _ = writeln!(out, "\n**{summary}**");
        if !s.findings.is_empty() {
            let _ = writeln!(
                out,
                "\n<details><summary>{} trace(s) with a retry storm</summary>\n",
                s.findings.len()
            );
            for f in s.findings.iter().take(MAX_FINDINGS_SHOWN) {
                let _ = writeln!(out, "- `{}`: {}", f.trace_id, f.describe());
            }
            if s.findings.len() > MAX_FINDINGS_SHOWN {
                let _ = writeln!(
                    out,
                    "- ... and {} more",
                    s.findings.len() - MAX_FINDINGS_SHOWN
                );
            }
            let _ = writeln!(out, "\n</details>");
        }
    }
    let _ = writeln!(
        out,
        "\n<sub>A metric regresses only if its increase is above tolerance **and** the 95% bootstrap interval excludes zero.</sub>"
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::detectors::RetryStormFinding;
    use crate::span::SpanKind;

    fn finding(i: usize) -> RetryStormFinding {
        RetryStormFinding {
            trace_id: format!("{i:032x}"),
            kind: SpanKind::Tool,
            name: "web_search".into(),
            count: 3,
            parent_span_id: Some("00000000000000aa".into()),
        }
    }

    fn report_with_storms(flagged: usize, status: Status, mode: Mode) -> GateReport {
        GateReport {
            base_traces: 60,
            cand_traces: 60,
            metrics: vec![],
            tool_loop: None,
            retry_storm: Some(DetectorResult {
                mode,
                base_flagged: 0,
                base_total: 60,
                cand_flagged: flagged,
                cand_total: 60,
                findings: (0..flagged).map(finding).collect(),
                status,
            }),
            verdict: Verdict::Warn,
        }
    }

    #[test]
    fn terminal_lists_retry_storms() {
        let out = terminal(&report_with_storms(2, Status::Regressed, Mode::Warn));
        assert!(out.contains(
            "retry_storm: 2/60 candidate traces have a retry storm (baseline 0/60): REGRESSED (warn)"
        ));
        assert!(out.contains(
            "  trace 00000000000000000000000000000001: tool web_search failed 3x in a row under span 00000000000000aa"
        ));
        assert!(out.contains("result: PASS with warnings"));
    }

    #[test]
    fn markdown_lists_retry_storms_in_a_details_block() {
        let md = markdown(&report_with_storms(2, Status::Regressed, Mode::Fail));
        assert!(md.contains(
            "**retry_storm: 2/60 candidate traces have a retry storm (baseline 0/60): REGRESSED**"
        ));
        assert!(md.contains("<summary>2 trace(s) with a retry storm</summary>"));
        assert!(md.contains(
            "- `00000000000000000000000000000000`: tool `web_search` failed 3x in a row under span 00000000000000aa"
        ));
    }

    #[test]
    fn a_clean_run_shows_the_summary_line_only() {
        let r = report_with_storms(0, Status::Pass, Mode::Warn);
        assert!(
            terminal(&r).contains(
                "retry_storm: 0/60 candidate traces have a retry storm (baseline 0/60): ok"
            )
        );
        assert!(!markdown(&r).contains("<details>"));
    }

    #[test]
    fn long_lists_of_findings_are_cut_off() {
        let r = report_with_storms(13, Status::Regressed, Mode::Warn);
        assert!(terminal(&r).contains("  ... and 3 more"));
        assert!(markdown(&r).contains("- ... and 3 more"));
    }

    #[test]
    fn a_detector_that_is_off_is_not_mentioned() {
        let mut r = report_with_storms(0, Status::Pass, Mode::Off);
        r.retry_storm = None;
        assert!(!terminal(&r).contains("retry_storm"));
        assert!(!markdown(&r).contains("retry_storm"));
    }
}
