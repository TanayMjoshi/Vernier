//! The canonical, vendor-neutral span that the rest of Vernier works with.
//!
//! Every OTLP span that arrives, whatever instrumentation library produced it,
//! is flattened into a [`NormalizedSpan`] by [`crate::normalize`]. Storage,
//! statistics and detectors only ever see this struct, so supporting a new
//! instrumentation convention means touching the normalizer and nothing else.

/// What role a span plays in an agent run.
///
/// Stored as a `u8` in Parquet, so the discriminants are part of the on-disk
/// format: never renumber them, only append.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum SpanKind {
    /// Anything we could not classify (HTTP calls, DB queries, test harness spans...).
    Other = 0,
    /// A call to a language model.
    Llm = 1,
    /// A tool / function call made by an agent.
    Tool = 2,
    /// An agent invocation that wraps LLM and tool calls.
    Agent = 3,
}

impl SpanKind {
    pub fn from_u8(v: u8) -> SpanKind {
        match v {
            1 => SpanKind::Llm,
            2 => SpanKind::Tool,
            3 => SpanKind::Agent,
            _ => SpanKind::Other,
        }
    }

    /// LLM and tool calls are the "steps" an agent takes.
    pub fn is_step(self) -> bool {
        matches!(self, SpanKind::Llm | SpanKind::Tool)
    }
}

/// OTLP status code, kept as the same numbers OTLP uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum StatusCode {
    Unset = 0,
    Ok = 1,
    Error = 2,
}

impl StatusCode {
    pub fn from_u8(v: u8) -> StatusCode {
        match v {
            1 => StatusCode::Ok,
            2 => StatusCode::Error,
            _ => StatusCode::Unset,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct NormalizedSpan {
    pub trace_id: [u8; 16],
    pub span_id: [u8; 8],
    pub parent_span_id: Option<[u8; 8]>,
    /// The span's own name, kept so reports can show something human-readable.
    pub name: String,
    pub start_time_ns: u64,
    pub duration_ns: u64,
    /// Time to first token, only known for streaming LLM calls.
    pub ttft_ns: Option<u64>,
    pub kind: SpanKind,
    pub model: Option<String>,
    pub tool_name: Option<String>,
    /// First 8 bytes of SHA-256 over the canonicalized tool arguments.
    /// Two calls with the same arguments (even with keys in a different
    /// order) get the same hash, which is what loop detection needs.
    pub tool_args_hash: Option<[u8; 8]>,
    pub input_tokens: Option<u32>,
    pub output_tokens: Option<u32>,
    pub status: StatusCode,
}

impl NormalizedSpan {
    /// Total tokens for this span, treating a missing count as zero.
    pub fn total_tokens(&self) -> u64 {
        self.input_tokens.unwrap_or(0) as u64 + self.output_tokens.unwrap_or(0) as u64
    }

    pub fn is_error(&self) -> bool {
        self.status == StatusCode::Error
    }
}

#[cfg(test)]
pub(crate) mod test_util {
    use super::*;

    /// Builder used across unit tests to make spans without repeating every field.
    pub fn span(trace: u8, id: u8, kind: SpanKind, start_ms: u64) -> NormalizedSpan {
        NormalizedSpan {
            trace_id: [trace; 16],
            span_id: [id; 8],
            parent_span_id: None,
            name: format!("span-{id}"),
            start_time_ns: start_ms * 1_000_000,
            duration_ns: 10_000_000,
            ttft_ns: None,
            kind,
            model: None,
            tool_name: None,
            tool_args_hash: None,
            input_tokens: None,
            output_tokens: None,
            status: StatusCode::Unset,
        }
    }
}
