//! Behavioral detectors: deterministic rules over a single trace.
//!
//! Statistics catch "the suite got 20% more expensive". Detectors catch
//! specific failure modes inside one trajectory, and can point at the exact
//! trace and tool sequence so a reviewer can see what went wrong.

use std::collections::HashMap;

use crate::config::{RetryStormConfig, ToolLoopConfig};
use crate::span::SpanKind;
use crate::trace::{Call, ToolCall, TraceSummary};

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

#[derive(Debug, Clone, PartialEq)]
pub struct RetryStormFinding {
    pub trace_id: String,
    /// `SpanKind::Llm` or `SpanKind::Tool`.
    pub kind: SpanKind,
    /// The model or tool that kept failing.
    pub name: String,
    /// How many calls failed in a row.
    pub count: usize,
    /// Hex id of the span the calls ran under. `None` at the top of the trace.
    pub parent_span_id: Option<String>,
}

impl RetryStormFinding {
    pub fn describe(&self) -> String {
        let what = match self.kind {
            SpanKind::Llm => "model",
            _ => "tool",
        };
        let place = match &self.parent_span_id {
            Some(id) => format!("under span {id}"),
            None => "at the top of the trace".to_string(),
        };
        format!(
            "{what} `{}` failed {}x in a row {place}",
            self.name, self.count
        )
    }
}

/// A streak of failing calls that has not been broken yet.
struct Streak {
    /// Index in `TraceSummary::calls` of the latest call in the streak.
    last: usize,
    count: usize,
}

/// Does `call` look like another attempt at `prev`?
///
/// Same target, and it started only after `prev` had finished. The second
/// condition keeps a parallel fan-out (five `search` calls fired at once that
/// all fail together) from being counted as five retries.
fn is_retry_of(prev: &Call, call: &Call) -> bool {
    prev.name == call.name && call.start_ns >= prev.end_ns
}

/// Find the longest retry storm in one trace, if any: `min_failures` or more
/// failing calls in a row to the same model or tool under one parent span.
///
/// "In a row" is judged separately for tool calls and for LLM calls. An agent
/// that keeps hitting a broken tool produces `tool fails, LLM reads the
/// error, tool fails, ...`, and those LLM calls must not hide the streak (the
/// same reasoning as in [`detect_tool_loop`]). What does end a streak is a
/// call of the same kind under the same parent that succeeded, or that went
/// to a different model or tool.
///
/// Arguments are deliberately ignored: retrying with tweaked arguments and
/// still failing is exactly the behaviour worth pointing at. An LLM call
/// whose model is unknown never counts, for the same reason unknown arguments
/// never match in a tool loop.
///
/// Relies on `trace.calls` being in start-time order.
pub fn detect_retry_storm(
    trace: &TraceSummary,
    cfg: &RetryStormConfig,
) -> Option<RetryStormFinding> {
    if cfg.min_failures < 2 {
        return None;
    }
    let calls = &trace.calls;

    // One open streak per (parent span, kind of call).
    let mut open: HashMap<(Option<[u8; 8]>, SpanKind), Streak> = HashMap::new();
    // The longest streak that reached the threshold. Only replaced by a
    // strictly longer one, so ties go to the earliest: the result never
    // depends on the hash map's iteration order.
    let mut best: Option<Streak> = None;

    for (i, call) in calls.iter().enumerate() {
        let key = (call.parent, call.kind);
        if !call.failed || call.name.is_none() {
            open.remove(&key);
            continue;
        }
        let count = match open.get(&key) {
            Some(streak) if is_retry_of(&calls[streak.last], call) => streak.count + 1,
            _ => 1,
        };
        open.insert(key, Streak { last: i, count });

        let longest_so_far = best.as_ref().map_or(0, |b| b.count);
        if count >= cfg.min_failures && count > longest_so_far {
            best = Some(Streak { last: i, count });
        }
    }

    let best = best?;
    let call = &calls[best.last];
    Some(RetryStormFinding {
        trace_id: trace.trace_id_hex(),
        kind: call.kind,
        // A streak only ever contains calls with a known name.
        name: call.name.clone()?,
        count: best.count,
        parent_span_id: call.parent.map(hex::encode),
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
            calls: vec![],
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

    // ---- retry_storm ----

    use SpanKind::{Llm, Tool};

    const FAIL: bool = true;
    const OK: bool = false;

    /// One call under parent span `parent` (0 means "no parent"). Calls are
    /// spaced out later by [`calls_trace`], so they never overlap.
    fn call(parent: u8, kind: SpanKind, name: &str, failed: bool) -> Call {
        Call {
            parent: (parent != 0).then_some([parent; 8]),
            kind,
            // An empty name means "model unknown" in these tests.
            name: (!name.is_empty()).then(|| name.to_string()),
            start_ns: 0,
            end_ns: 0,
            failed,
        }
    }

    /// A trace made of `calls`, run one after another: call `i` takes
    /// `10*i .. 10*i + 5`.
    fn calls_trace(mut calls: Vec<Call>) -> TraceSummary {
        for (i, c) in calls.iter_mut().enumerate() {
            c.start_ns = 10 * i as u64;
            c.end_ns = c.start_ns + 5;
        }
        TraceSummary {
            calls,
            ..trace(&[])
        }
    }

    fn storm(calls: Vec<Call>) -> Option<RetryStormFinding> {
        detect_retry_storm(&calls_trace(calls), &RetryStormConfig::default())
    }

    #[test]
    fn flags_three_failing_calls_to_one_tool() {
        let f = storm(vec![
            call(1, Tool, "search", OK),
            call(1, Tool, "search", FAIL),
            call(1, Tool, "search", FAIL),
            call(1, Tool, "search", FAIL),
        ])
        .unwrap();
        assert_eq!(
            f,
            RetryStormFinding {
                trace_id: "00".repeat(16),
                kind: Tool,
                name: "search".into(),
                count: 3,
                parent_span_id: Some("01".repeat(8)),
            }
        );
        assert_eq!(
            f.describe(),
            "tool `search` failed 3x in a row under span 0101010101010101"
        );
    }

    #[test]
    fn two_failures_are_below_the_default_threshold() {
        assert!(
            storm(vec![
                call(1, Tool, "search", FAIL),
                call(1, Tool, "search", FAIL),
            ])
            .is_none()
        );
    }

    #[test]
    fn threshold_is_configurable() {
        let t = calls_trace(vec![
            call(1, Tool, "search", FAIL),
            call(1, Tool, "search", FAIL),
            call(1, Tool, "search", FAIL),
        ]);
        let with = |min_failures| RetryStormConfig {
            min_failures,
            ..RetryStormConfig::default()
        };
        assert!(detect_retry_storm(&t, &with(2)).is_some());
        assert!(detect_retry_storm(&t, &with(3)).is_some());
        assert!(detect_retry_storm(&t, &with(4)).is_none());
        // Below 2 the detector is off: "one failure" is not a storm.
        assert!(detect_retry_storm(&t, &with(1)).is_none());
        assert!(detect_retry_storm(&t, &with(0)).is_none());
    }

    #[test]
    fn a_success_in_between_breaks_the_streak() {
        assert!(
            storm(vec![
                call(1, Tool, "search", FAIL),
                call(1, Tool, "search", FAIL),
                call(1, Tool, "search", OK),
                call(1, Tool, "search", FAIL),
                call(1, Tool, "search", FAIL),
            ])
            .is_none()
        );
    }

    #[test]
    fn a_call_to_another_tool_breaks_the_streak() {
        // Failing or not, a different tool in between means these are not
        // three attempts in a row at the same thing.
        for other in [OK, FAIL] {
            assert!(
                storm(vec![
                    call(1, Tool, "search", FAIL),
                    call(1, Tool, "search", FAIL),
                    call(1, Tool, "read", other),
                    call(1, Tool, "search", FAIL),
                ])
                .is_none()
            );
        }
    }

    #[test]
    fn llm_calls_between_tool_failures_do_not_hide_the_streak() {
        // The usual agent loop: the tool fails, the model reads the error
        // and tries the same tool again.
        let f = storm(vec![
            call(1, Tool, "search", FAIL),
            call(1, Llm, "gpt-x", OK),
            call(1, Tool, "search", FAIL),
            call(1, Llm, "gpt-x", OK),
            call(1, Tool, "search", FAIL),
        ])
        .unwrap();
        assert_eq!((f.kind, f.name.as_str(), f.count), (Tool, "search", 3));
    }

    #[test]
    fn flags_a_failing_model() {
        let f = storm(vec![
            call(1, Llm, "gpt-x", FAIL),
            call(1, Llm, "gpt-x", FAIL),
            call(1, Llm, "gpt-x", FAIL),
            call(1, Llm, "gpt-x", OK),
        ])
        .unwrap();
        assert_eq!((f.kind, f.name.as_str(), f.count), (Llm, "gpt-x", 3));
        assert!(f.describe().starts_with("model `gpt-x` failed 3x"));
    }

    #[test]
    fn a_fallback_to_another_model_is_not_a_storm() {
        assert!(
            storm(vec![
                call(1, Llm, "gpt-x", FAIL),
                call(1, Llm, "gpt-x", FAIL),
                call(1, Llm, "gpt-y", FAIL),
            ])
            .is_none()
        );
    }

    #[test]
    fn unknown_model_never_counts() {
        assert!(
            storm(vec![
                call(1, Llm, "", FAIL),
                call(1, Llm, "", FAIL),
                call(1, Llm, "", FAIL),
            ])
            .is_none()
        );
    }

    #[test]
    fn failures_under_different_parents_are_not_combined() {
        assert!(
            storm(vec![
                call(1, Tool, "search", FAIL),
                call(2, Tool, "search", FAIL),
                call(3, Tool, "search", FAIL),
            ])
            .is_none()
        );
    }

    #[test]
    fn interleaved_parents_keep_separate_streaks() {
        // Two sub-agents running side by side. Only the one under parent 2
        // has three failures in a row.
        let f = storm(vec![
            call(2, Tool, "search", FAIL),
            call(1, Tool, "search", FAIL),
            call(2, Tool, "search", FAIL),
            call(1, Tool, "search", OK),
            call(2, Tool, "search", FAIL),
        ])
        .unwrap();
        assert_eq!(f.parent_span_id, Some("02".repeat(8)));
        assert_eq!(f.count, 3);
    }

    #[test]
    fn calls_without_a_parent_are_grouped_together() {
        let f = storm(vec![
            call(0, Tool, "search", FAIL),
            call(0, Tool, "search", FAIL),
            call(0, Tool, "search", FAIL),
        ])
        .unwrap();
        assert_eq!(f.parent_span_id, None);
        assert_eq!(
            f.describe(),
            "tool `search` failed 3x in a row at the top of the trace"
        );
    }

    #[test]
    fn reports_the_longest_streak_and_the_first_on_a_tie() {
        let f = storm(vec![
            call(1, Tool, "read", FAIL),
            call(1, Tool, "read", FAIL),
            call(1, Tool, "read", FAIL),
            call(1, Tool, "search", FAIL),
            call(1, Tool, "search", FAIL),
            call(1, Tool, "search", FAIL),
            call(1, Tool, "search", FAIL),
            call(1, Tool, "write", FAIL),
            call(1, Tool, "write", FAIL),
            call(1, Tool, "write", FAIL),
            call(1, Tool, "write", FAIL),
        ])
        .unwrap();
        assert_eq!((f.name.as_str(), f.count), ("search", 4));
    }

    #[test]
    fn parallel_failures_are_not_retries() {
        // Three calls fired at the same moment that all fail together.
        let mut t = calls_trace(vec![
            call(1, Tool, "search", FAIL),
            call(1, Tool, "search", FAIL),
            call(1, Tool, "search", FAIL),
        ]);
        for c in &mut t.calls {
            c.start_ns = 0;
            c.end_ns = 5;
        }
        assert!(detect_retry_storm(&t, &RetryStormConfig::default()).is_none());

        // A retry may start the instant the previous attempt ends.
        for (i, c) in t.calls.iter_mut().enumerate() {
            c.start_ns = 5 * i as u64;
            c.end_ns = c.start_ns + 5;
        }
        assert!(detect_retry_storm(&t, &RetryStormConfig::default()).is_some());
    }

    #[test]
    fn a_trace_without_failures_is_clean() {
        assert!(
            storm(vec![
                call(1, Llm, "gpt-x", OK),
                call(1, Tool, "search", OK),
                call(1, Llm, "gpt-x", OK),
            ])
            .is_none()
        );
        assert!(storm(vec![]).is_none());
    }
}
