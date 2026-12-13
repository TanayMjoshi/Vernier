//! Render a [`GateReport`] for humans: a terminal table and GitHub markdown.

use std::fmt::Write;

use crate::config::Mode;
use crate::gate::{GateReport, LoopResult, MetricResult, Status, Verdict};
use crate::stats::DeltaKind;

/// How many looping traces to list before summarizing the rest.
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
        let _ = writeln!(out, "\n{}", loop_summary(l));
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
    let _ = writeln!(out, "\nresult: {}", verdict_label(r.verdict));
    out
}

fn loop_summary(l: &LoopResult) -> String {
    format!(
        "tool_loop: {}/{} candidate traces loop (baseline {}/{}): {}",
        l.cand_flagged,
        l.cand_total,
        l.base_flagged,
        l.base_total,
        status_label(l.status, l.mode)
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
        let _ = writeln!(out, "\n**{}**", loop_summary(l));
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
    let _ = writeln!(
        out,
        "\n<sub>A metric regresses only if its increase is above tolerance **and** the 95% bootstrap interval excludes zero.</sub>"
    );
    out
}
