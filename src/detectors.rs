//! Behavioral detectors: deterministic rules over a single trace.
//!
//! Statistics catch "the suite got 20% more expensive". Detectors catch
//! specific failure modes inside one trajectory, and can point at the exact
//! trace and tool sequence so a reviewer can see what went wrong.

use crate::config::ToolLoopConfig;
use crate::trace::{ToolCall, TraceSummary};

#[derive(Debug, Clone, PartialEq)]
pub enum LoopKind {
    /// The same tool was called with identical arguments `count` times in a row.
    Repeat { tool: String, count: usize },
    /// Two calls alternated `A, B, A, B, ...` for `cycles` full cycles.
    PingPong { a: String, b: String, cycles: usize },
}

#[derive(Debug, Clone)]
pub struct LoopFinding {
    pub trace_id: String,
    pub kind: LoopKind,
    /// The trace's full tool-name sequence, for the report.
    pub sequence: Vec<String>,
}

impl LoopFinding {
    pub fn describe(&self) -> String {
        match &self.kind {
            LoopKind::Repeat { tool, count } => {
                format!("`{tool}` called {count}x in a row with identical arguments")
            }
            LoopKind::PingPong { a, b, cycles } => {
                format!("`{a}` ↔ `{b}` oscillated for {cycles} cycles with identical arguments")
            }
        }
    }
}

/// Find the most severe loop in one trace, if any.
///
/// Calls whose arguments we couldn't see (`args_hash == None`) never match
/// each other: calling `search` three times with unknown arguments might be
/// three different searches, and a false alarm costs more trust than a miss.
pub fn detect_tool_loop(trace: &TraceSummary, cfg: &ToolLoopConfig) -> Option<LoopFinding> {
    let seq = &trace.tool_sequence;
    let same = |a: &ToolCall, b: &ToolCall| a.args_hash.is_some() && a == b;

    let mut best: Option<LoopKind> = None;

    // 1. Runs of identical consecutive calls.
    if cfg.min_repeats >= 2 {
        let mut i = 0;
        while i < seq.len() {
            let mut j = i + 1;
            while j < seq.len() && same(&seq[i], &seq[j]) {
                j += 1;
            }
            let count = j - i;
            let longer = match &best {
                Some(LoopKind::Repeat { count: c, .. }) => count > *c,
                _ => true,
            };
            if count >= cfg.min_repeats && longer {
                best = Some(LoopKind::Repeat {
                    tool: seq[i].name.clone(),
                    count,
                });
            }
            i = j;
        }
    }

    // 2. A,B,A,B oscillation: the call two positions back matches, and the
    //    neighbours differ. Track the longest such stretch.
    if best.is_none() && cfg.min_ping_pong_cycles >= 2 {
        let needed = cfg.min_ping_pong_cycles * 2;
        let mut start = 0;
        for i in 0..seq.len() {
            let continues = i >= 2 && same(&seq[i], &seq[i - 2]) && seq[i] != seq[i - 1];
            if i >= 2 && !continues {
                start = i - 1;
            }
            let len = i + 1 - start;
            if continues && len >= needed {
                best = Some(LoopKind::PingPong {
                    a: seq[start].name.clone(),
                    b: seq[start + 1].name.clone(),
                    cycles: len / 2,
                });
            }
        }
    }

    best.map(|kind| LoopFinding {
        trace_id: trace.trace_id_hex(),
        kind,
        sequence: seq.iter().map(|c| c.name.clone()).collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trace(calls: &[(&str, u8)]) -> TraceSummary {
        TraceSummary {
            trace_id: [0; 16],
            tokens: 0,
            llm_calls: 0,
            tool_calls: calls.len() as u32,
            duration_ns: 0,
            has_error: false,
            ttfts_ns: vec![],
            tool_sequence: calls
                .iter()
                .map(|(n, h)| ToolCall {
                    name: n.to_string(),
                    // 0 means "arguments unknown" in these tests.
                    args_hash: (*h != 0).then_some([*h; 8]),
                })
                .collect(),
        }
    }

    fn cfg() -> ToolLoopConfig {
        ToolLoopConfig::default()
    }

    #[test]
    fn flags_three_identical_calls() {
        let f = detect_tool_loop(
            &trace(&[("plan", 1), ("search", 2), ("search", 2), ("search", 2)]),
            &cfg(),
        )
        .unwrap();
        assert_eq!(
            f.kind,
            LoopKind::Repeat {
                tool: "search".into(),
                count: 3
            }
        );
    }

    #[test]
    fn different_arguments_are_not_a_loop() {
        assert!(
            detect_tool_loop(
                &trace(&[("search", 1), ("search", 2), ("search", 3)]),
                &cfg()
            )
            .is_none()
        );
    }

    #[test]
    fn unknown_arguments_never_match() {
        assert!(
            detect_tool_loop(
                &trace(&[("search", 0), ("search", 0), ("search", 0)]),
                &cfg()
            )
            .is_none()
        );
    }

    #[test]
    fn two_repeats_is_below_default_threshold() {
        assert!(detect_tool_loop(&trace(&[("search", 1), ("search", 1)]), &cfg()).is_none());
    }

    #[test]
    fn flags_ping_pong() {
        let f = detect_tool_loop(
            &trace(&[
                ("start", 9),
                ("read", 1),
                ("write", 2),
                ("read", 1),
                ("write", 2),
            ]),
            &cfg(),
        )
        .unwrap();
        assert_eq!(
            f.kind,
            LoopKind::PingPong {
                a: "read".into(),
                b: "write".into(),
                cycles: 2
            }
        );
    }

    #[test]
    fn ping_pong_needs_identical_arguments() {
        assert!(
            detect_tool_loop(
                &trace(&[("read", 1), ("write", 2), ("read", 3), ("write", 4)]),
                &cfg()
            )
            .is_none()
        );
    }

    #[test]
    fn normal_trajectory_is_clean() {
        assert!(
            detect_tool_loop(
                &trace(&[("search", 1), ("read", 2), ("summarize", 3)]),
                &cfg()
            )
            .is_none()
        );
    }
}
