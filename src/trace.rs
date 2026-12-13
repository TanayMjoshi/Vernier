//! Group spans into traces and compute per-trace numbers.
//!
//! Vernier gates at the *trace* level: one trace is one agent run (one test
//! case, one trajectory). "Tokens per trace" is a much more stable signal than
//! "tokens per LLM call", because a regression often shows up as the agent
//! making more calls rather than bigger ones.

use std::collections::BTreeMap;

use crate::span::{NormalizedSpan, SpanKind};

/// One step in a trace's tool-call sequence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCall {
    pub name: String,
    pub args_hash: Option<[u8; 8]>,
}

/// One LLM or tool call, with just enough context to tell a retry from a
/// fresh call: which span it ran under, what it called, when, and whether it
/// failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Call {
    /// The span this call ran under. `None` for a call at the top of the trace.
    pub parent: Option<[u8; 8]>,
    /// Always `SpanKind::Llm` or `SpanKind::Tool`.
    pub kind: SpanKind,
    /// The model (LLM calls) or the tool name (tool calls). `None` when an
    /// LLM span didn't say which model it called.
    pub name: Option<String>,
    pub start_ns: u64,
    pub end_ns: u64,
    /// The span's status was `ERROR`.
    pub failed: bool,
}

#[derive(Debug, Clone)]
pub struct TraceSummary {
    pub trace_id: [u8; 16],
    /// Sum of input + output tokens over LLM spans only. Agent spans often
    /// repeat their children's totals, so counting them would double count.
    pub tokens: u64,
    pub llm_calls: u32,
    pub tool_calls: u32,
    /// Wall clock from the first span's start to the last span's end.
    pub duration_ns: u64,
    pub has_error: bool,
    /// TTFT of each streaming LLM call in this trace.
    pub ttfts_ns: Vec<u64>,
    /// Tool calls in start-time order. LLM calls between them are skipped, so
    /// `search, search, search` is visible as a repeat even though an LLM
    /// call sits between each pair.
    pub tool_sequence: Vec<ToolCall>,
    /// Every LLM and tool call in start-time order. Unlike `tool_sequence`
    /// this keeps the parent span and the outcome of each call, which is
    /// what retry detection needs.
    pub calls: Vec<Call>,
}

impl TraceSummary {
    /// LLM calls plus tool calls: how many "moves" the agent made.
    pub fn steps(&self) -> u32 {
        self.llm_calls + self.tool_calls
    }

    pub fn trace_id_hex(&self) -> String {
        hex::encode(self.trace_id)
    }
}

/// Build summaries for every trace that looks like an agent run, meaning it
/// has at least one LLM, tool or agent span. Traces made only of HTTP or test
/// harness spans are ignored so they don't dilute the statistics.
pub fn summarize(spans: &[NormalizedSpan]) -> Vec<TraceSummary> {
    let mut by_trace: BTreeMap<[u8; 16], Vec<&NormalizedSpan>> = BTreeMap::new();
    for s in spans {
        by_trace.entry(s.trace_id).or_default().push(s);
    }

    let mut out = Vec::with_capacity(by_trace.len());
    for (trace_id, mut group) in by_trace {
        if !group.iter().any(|s| s.kind != SpanKind::Other) {
            continue;
        }
        group.sort_by_key(|s| (s.start_time_ns, s.span_id));

        let first_start = group.iter().map(|s| s.start_time_ns).min().unwrap_or(0);
        let last_end = group
            .iter()
            .map(|s| s.start_time_ns + s.duration_ns)
            .max()
            .unwrap_or(0);

        let mut t = TraceSummary {
            trace_id,
            tokens: 0,
            llm_calls: 0,
            tool_calls: 0,
            duration_ns: last_end.saturating_sub(first_start),
            has_error: group.iter().any(|s| s.is_error()),
            ttfts_ns: Vec::new(),
            tool_sequence: Vec::new(),
            calls: Vec::new(),
        };
        for s in &group {
            // What this span called, if it is an LLM or tool call at all.
            let call_name = match s.kind {
                SpanKind::Llm => {
                    t.llm_calls += 1;
                    t.tokens += s.total_tokens();
                    if let Some(ttft) = s.ttft_ns {
                        t.ttfts_ns.push(ttft);
                    }
                    s.model.clone()
                }
                SpanKind::Tool => {
                    t.tool_calls += 1;
                    let name = s.tool_name.clone().unwrap_or_else(|| s.name.clone());
                    t.tool_sequence.push(ToolCall {
                        name: name.clone(),
                        args_hash: s.tool_args_hash,
                    });
                    Some(name)
                }
                SpanKind::Agent | SpanKind::Other => continue,
            };
            t.calls.push(Call {
                parent: s.parent_span_id,
                kind: s.kind,
                name: call_name,
                start_ns: s.start_time_ns,
                end_ns: s.start_time_ns.saturating_add(s.duration_ns),
                failed: s.is_error(),
            });
        }
        out.push(t);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::span::StatusCode;
    use crate::span::test_util::span;

    #[test]
    fn summarizes_steps_tokens_and_tool_order() {
        let mut agent = span(1, 1, SpanKind::Agent, 0);
        agent.input_tokens = Some(999); // must not be double counted
        let mut llm1 = span(1, 2, SpanKind::Llm, 1);
        llm1.input_tokens = Some(10);
        llm1.output_tokens = Some(5);
        let mut tool_b = span(1, 3, SpanKind::Tool, 30);
        tool_b.tool_name = Some("b".into());
        let mut tool_a = span(1, 4, SpanKind::Tool, 20);
        tool_a.tool_name = Some("a".into());
        tool_a.status = StatusCode::Error;
        let noise_only = span(9, 5, SpanKind::Other, 0);

        let traces = summarize(&[agent, llm1, tool_b, tool_a, noise_only]);
        assert_eq!(traces.len(), 1, "trace with only Other spans is ignored");
        let t = &traces[0];
        assert_eq!(t.tokens, 15);
        assert_eq!(t.steps(), 3);
        assert!(t.has_error);
        let names: Vec<_> = t.tool_sequence.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["a", "b"]);
        assert_eq!(t.duration_ns, 40_000_000); // 0ms .. 30ms + 10ms
    }

    #[test]
    fn calls_keep_parent_outcome_and_start_order() {
        let agent = span(1, 1, SpanKind::Agent, 0);
        let mut llm = span(1, 2, SpanKind::Llm, 10);
        llm.parent_span_id = Some([1; 8]);
        llm.model = Some("gpt-x".into());
        // Starts first but is listed last, to check the ordering.
        let mut tool = span(1, 3, SpanKind::Tool, 5);
        tool.parent_span_id = Some([1; 8]);
        tool.tool_name = Some("search".into());
        tool.status = StatusCode::Error;
        let mut unnamed_llm = span(1, 4, SpanKind::Llm, 20);
        unnamed_llm.status = StatusCode::Ok;

        let traces = summarize(&[agent, llm, unnamed_llm, tool]);
        let calls = &traces[0].calls;
        // The agent span is not a call; the three others are, in start order.
        assert_eq!(calls.len(), 3);
        assert_eq!(
            calls[0],
            Call {
                parent: Some([1; 8]),
                kind: SpanKind::Tool,
                name: Some("search".into()),
                start_ns: 5_000_000,
                end_ns: 15_000_000,
                failed: true,
            }
        );
        assert_eq!(calls[1].name.as_deref(), Some("gpt-x"));
        assert!(!calls[1].failed);
        assert_eq!(calls[2].name, None, "an LLM span without a model");
        assert_eq!(calls[2].parent, None);
    }
}
