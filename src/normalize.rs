//! OTLP attribute normalizer.
//!
//! Instrumentation libraries disagree on attribute names. The same "prompt
//! tokens" number shows up as `gen_ai.usage.input_tokens` (OpenTelemetry GenAI
//! semantic conventions), `llm.token_count.prompt` (OpenInference / Arize
//! Phoenix) or `gen_ai.usage.prompt_tokens` (older OpenLLMetry releases).
//!
//! This module turns any of them into one [`NormalizedSpan`]. Each canonical
//! field has an ordered list of keys; the first key present wins. Adding
//! support for another library is usually one more string in a list below.

use std::collections::HashMap;

use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use opentelemetry_proto::tonic::common::v1::{AnyValue, KeyValue, any_value::Value};
use opentelemetry_proto::tonic::trace::v1::Span;
use sha2::{Digest, Sha256};

use crate::span::{NormalizedSpan, SpanKind, StatusCode};

const MODEL_KEYS: &[&str] = &[
    "gen_ai.request.model", // OTel GenAI semconv
    "llm.model_name",       // OpenInference
    "gen_ai.response.model",
    "llm.request.model",
];

const INPUT_TOKEN_KEYS: &[&str] = &[
    "gen_ai.usage.input_tokens",  // OTel GenAI semconv (current)
    "llm.token_count.prompt",     // OpenInference
    "gen_ai.usage.prompt_tokens", // OTel GenAI semconv (older) / OpenLLMetry
    "llm.usage.prompt_tokens",
];

const OUTPUT_TOKEN_KEYS: &[&str] = &[
    "gen_ai.usage.output_tokens",
    "llm.token_count.completion",
    "gen_ai.usage.completion_tokens",
    "llm.usage.completion_tokens",
];

const TOOL_NAME_KEYS: &[&str] = &["gen_ai.tool.name", "tool.name"];

/// Keys that hold the arguments a tool was called with.
/// `input.value` (OpenInference) and `traceloop.entity.input` (OpenLLMetry)
/// are generic "span input" keys, so they are only consulted for tool spans.
const TOOL_ARGS_KEYS: &[&str] = &["gen_ai.tool.call.arguments"];
const TOOL_ARGS_FALLBACK_KEYS: &[&str] = &["input.value", "traceloop.entity.input"];

/// Explicit time-to-first-token attributes. These are best-effort: there is
/// no settled convention for TTFT on spans yet, so most streaming suites are
/// covered by the `first_token` span event fallback instead.
const TTFT_SECONDS_KEYS: &[&str] = &["gen_ai.server.time_to_first_token"];
const TTFT_MS_KEYS: &[&str] = &["llm.latency.ttft_ms"];

/// Normalize every span in one OTLP export request.
pub fn normalize_request(req: &ExportTraceServiceRequest) -> Vec<NormalizedSpan> {
    let mut out = Vec::new();
    for rs in &req.resource_spans {
        for ss in &rs.scope_spans {
            for span in &ss.spans {
                if let Some(n) = normalize_span(span) {
                    out.push(n);
                }
            }
        }
    }
    out
}

/// Normalize one span. Returns `None` for spans with malformed ids, which we
/// drop rather than store with made-up ids.
pub fn normalize_span(span: &Span) -> Option<NormalizedSpan> {
    let trace_id: [u8; 16] = span.trace_id.as_slice().try_into().ok()?;
    let span_id: [u8; 8] = span.span_id.as_slice().try_into().ok()?;
    let parent_span_id: Option<[u8; 8]> = span.parent_span_id.as_slice().try_into().ok();
    // An all-zero parent id means "no parent" in some exporters.
    let parent_span_id = parent_span_id.filter(|p| p != &[0u8; 8]);

    let attrs = AttrMap::new(&span.attributes);
    let kind = infer_kind(&attrs);

    let tool_name = if kind == SpanKind::Tool {
        attrs
            .first_str(TOOL_NAME_KEYS)
            .or_else(|| attrs.str("traceloop.entity.name"))
            .map(str::to_owned)
            .or_else(|| Some(tool_name_from_span_name(&span.name)))
    } else {
        attrs.first_str(TOOL_NAME_KEYS).map(str::to_owned)
    };

    let tool_args_hash = if kind == SpanKind::Tool {
        attrs
            .first_str(TOOL_ARGS_KEYS)
            .or_else(|| attrs.first_str(TOOL_ARGS_FALLBACK_KEYS))
            .map(hash_tool_args)
    } else {
        None
    };

    let start = span.start_time_unix_nano;
    let duration_ns = span.end_time_unix_nano.saturating_sub(start);

    let status = match span.status.as_ref().map(|s| s.code) {
        Some(1) => StatusCode::Ok,
        Some(2) => StatusCode::Error,
        _ => StatusCode::Unset,
    };

    Some(NormalizedSpan {
        trace_id,
        span_id,
        parent_span_id,
        name: span.name.clone(),
        start_time_ns: start,
        duration_ns,
        ttft_ns: ttft_ns(span, &attrs),
        kind,
        model: attrs.first_str(MODEL_KEYS).map(str::to_owned),
        tool_name,
        tool_args_hash,
        input_tokens: attrs.first_u32(INPUT_TOKEN_KEYS),
        output_tokens: attrs.first_u32(OUTPUT_TOKEN_KEYS),
        status,
    })
}

/// Decide whether a span is an LLM call, a tool call, an agent or other.
/// Explicit "kind" attributes win over guessing from which keys are present.
fn infer_kind(attrs: &AttrMap) -> SpanKind {
    if let Some(op) = attrs.str("gen_ai.operation.name") {
        match op {
            "chat" | "text_completion" | "generate_content" => return SpanKind::Llm,
            "execute_tool" => return SpanKind::Tool,
            "invoke_agent" | "create_agent" => return SpanKind::Agent,
            // "embeddings" and unknown values fall through to the other rules.
            _ => {}
        }
    }
    if let Some(k) = attrs.str("openinference.span.kind") {
        match k.to_ascii_uppercase().as_str() {
            "LLM" => return SpanKind::Llm,
            "TOOL" => return SpanKind::Tool,
            "AGENT" => return SpanKind::Agent,
            _ => return SpanKind::Other, // CHAIN, RETRIEVER, EMBEDDING, ...
        }
    }
    if let Some(k) = attrs.str("traceloop.span.kind") {
        match k {
            "tool" => return SpanKind::Tool,
            "agent" => return SpanKind::Agent,
            _ => {}
        }
    }
    if attrs.first_str(TOOL_NAME_KEYS).is_some() {
        return SpanKind::Tool;
    }
    if attrs.first_str(MODEL_KEYS).is_some() || attrs.str("llm.request.type").is_some() {
        return SpanKind::Llm;
    }
    SpanKind::Other
}

/// The GenAI semconv names tool spans `execute_tool {tool_name}`.
fn tool_name_from_span_name(name: &str) -> String {
    name.strip_prefix("execute_tool ")
        .unwrap_or(name)
        .to_owned()
}

fn ttft_ns(span: &Span, attrs: &AttrMap) -> Option<u64> {
    if let Some(s) = TTFT_SECONDS_KEYS.iter().find_map(|k| attrs.f64(k)) {
        return Some((s * 1e9) as u64);
    }
    if let Some(ms) = TTFT_MS_KEYS.iter().find_map(|k| attrs.f64(k)) {
        return Some((ms * 1e6) as u64);
    }
    // Fallback: a span event marking the first streamed token.
    span.events
        .iter()
        .find(|e| {
            let n = e.name.to_ascii_lowercase();
            n.contains("first_token") || n.contains("first token")
        })
        .map(|e| e.time_unix_nano.saturating_sub(span.start_time_unix_nano))
}

/// Hash tool arguments so that semantically identical calls collide.
///
/// If the arguments are JSON we re-serialize them with object keys sorted, so
/// `{"a":1,"b":2}` and `{"b": 2, "a": 1}` hash the same. Non-JSON strings are
/// hashed as-is.
pub fn hash_tool_args(raw: &str) -> [u8; 8] {
    let canonical = match serde_json::from_str::<serde_json::Value>(raw) {
        Ok(v) => {
            let mut s = String::new();
            write_canonical(&v, &mut s);
            s
        }
        Err(_) => raw.to_owned(),
    };
    let digest = Sha256::digest(canonical.as_bytes());
    let mut out = [0u8; 8];
    out.copy_from_slice(&digest[..8]);
    out
}

/// Write JSON with sorted object keys and no whitespace. We do this by hand
/// instead of relying on serde_json's map ordering, which changes if any crate
/// in the dependency tree enables serde_json's `preserve_order` feature.
fn write_canonical(v: &serde_json::Value, out: &mut String) {
    use serde_json::Value as J;
    match v {
        J::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for (i, k) in keys.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&J::String((*k).clone()).to_string());
                out.push(':');
                write_canonical(&map[*k], out);
            }
            out.push('}');
        }
        J::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canonical(item, out);
            }
            out.push(']');
        }
        other => out.push_str(&other.to_string()),
    }
}

/// A borrowed lookup table over a span's attributes.
struct AttrMap<'a> {
    map: HashMap<&'a str, &'a AnyValue>,
}

impl<'a> AttrMap<'a> {
    fn new(kvs: &'a [KeyValue]) -> Self {
        let map = kvs
            .iter()
            .filter_map(|kv| kv.value.as_ref().map(|v| (kv.key.as_str(), v)))
            .collect();
        AttrMap { map }
    }

    fn value(&self, key: &str) -> Option<&'a Value> {
        self.map.get(key).and_then(|v| v.value.as_ref())
    }

    fn str(&self, key: &str) -> Option<&'a str> {
        match self.value(key)? {
            Value::StringValue(s) if !s.is_empty() => Some(s.as_str()),
            _ => None,
        }
    }

    fn first_str(&self, keys: &[&str]) -> Option<&'a str> {
        keys.iter().find_map(|k| self.str(k))
    }

    /// Numbers arrive as ints, doubles or even strings depending on the SDK.
    fn f64(&self, key: &str) -> Option<f64> {
        match self.value(key)? {
            Value::IntValue(i) => Some(*i as f64),
            Value::DoubleValue(d) => Some(*d),
            Value::StringValue(s) => s.trim().parse().ok(),
            _ => None,
        }
    }

    fn first_u32(&self, keys: &[&str]) -> Option<u32> {
        keys.iter().find_map(|k| {
            let v = self.f64(k)?;
            (v >= 0.0 && v <= u32::MAX as f64).then_some(v as u32)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentelemetry_proto::tonic::trace::v1::{Status, span::Event};

    fn kv_str(k: &str, v: &str) -> KeyValue {
        KeyValue {
            key: k.into(),
            value: Some(AnyValue {
                value: Some(Value::StringValue(v.into())),
            }),
            ..Default::default()
        }
    }

    fn kv_int(k: &str, v: i64) -> KeyValue {
        KeyValue {
            key: k.into(),
            value: Some(AnyValue {
                value: Some(Value::IntValue(v)),
            }),
            ..Default::default()
        }
    }

    fn base_span(attrs: Vec<KeyValue>) -> Span {
        Span {
            trace_id: vec![1; 16],
            span_id: vec![2; 8],
            name: "test".into(),
            start_time_unix_nano: 1_000,
            end_time_unix_nano: 5_000,
            attributes: attrs,
            ..Default::default()
        }
    }

    #[test]
    fn otel_genai_llm_span() {
        let s = normalize_span(&base_span(vec![
            kv_str("gen_ai.operation.name", "chat"),
            kv_str("gen_ai.request.model", "gpt-4o"),
            kv_int("gen_ai.usage.input_tokens", 120),
            kv_int("gen_ai.usage.output_tokens", 30),
        ]))
        .unwrap();
        assert_eq!(s.kind, SpanKind::Llm);
        assert_eq!(s.model.as_deref(), Some("gpt-4o"));
        assert_eq!(s.input_tokens, Some(120));
        assert_eq!(s.output_tokens, Some(30));
        assert_eq!(s.duration_ns, 4_000);
        assert_eq!(s.parent_span_id, None);
    }

    #[test]
    fn openinference_llm_span() {
        let s = normalize_span(&base_span(vec![
            kv_str("openinference.span.kind", "LLM"),
            kv_str("llm.model_name", "claude-sonnet"),
            kv_int("llm.token_count.prompt", 10),
            kv_int("llm.token_count.completion", 5),
        ]))
        .unwrap();
        assert_eq!(s.kind, SpanKind::Llm);
        assert_eq!(s.model.as_deref(), Some("claude-sonnet"));
        assert_eq!(s.total_tokens(), 15);
    }

    #[test]
    fn older_prompt_tokens_keys_and_string_numbers() {
        let s = normalize_span(&base_span(vec![
            kv_str("gen_ai.request.model", "m"),
            kv_str("gen_ai.usage.prompt_tokens", "42"),
            kv_int("gen_ai.usage.completion_tokens", 8),
        ]))
        .unwrap();
        assert_eq!(s.kind, SpanKind::Llm);
        assert_eq!(s.input_tokens, Some(42));
        assert_eq!(s.output_tokens, Some(8));
    }

    #[test]
    fn genai_key_wins_over_openinference_key() {
        let s = normalize_span(&base_span(vec![
            kv_str("gen_ai.request.model", "a"),
            kv_str("llm.model_name", "b"),
        ]))
        .unwrap();
        assert_eq!(s.model.as_deref(), Some("a"));
    }

    #[test]
    fn tool_span_name_from_semconv_span_name() {
        let mut sp = base_span(vec![
            kv_str("gen_ai.operation.name", "execute_tool"),
            kv_str("gen_ai.tool.call.arguments", r#"{"q":"rust","page":1}"#),
        ]);
        sp.name = "execute_tool web_search".into();
        let s = normalize_span(&sp).unwrap();
        assert_eq!(s.kind, SpanKind::Tool);
        assert_eq!(s.tool_name.as_deref(), Some("web_search"));
        assert_eq!(
            s.tool_args_hash,
            Some(hash_tool_args(r#"{"page":1,"q":"rust"}"#))
        );
    }

    #[test]
    fn openinference_tool_span_uses_input_value() {
        let s = normalize_span(&base_span(vec![
            kv_str("openinference.span.kind", "TOOL"),
            kv_str("tool.name", "get_weather"),
            kv_str("input.value", r#"{"city": "Pune"}"#),
        ]))
        .unwrap();
        assert_eq!(s.kind, SpanKind::Tool);
        assert_eq!(s.tool_name.as_deref(), Some("get_weather"));
        assert!(s.tool_args_hash.is_some());
    }

    #[test]
    fn canonical_hash_ignores_key_order_and_whitespace() {
        assert_eq!(
            hash_tool_args(r#"{"a":1,"b":{"y":2,"x":[1,2]}}"#),
            hash_tool_args(r#"{ "b": {"x": [1, 2], "y": 2}, "a": 1 }"#)
        );
        assert_ne!(hash_tool_args(r#"{"a":1}"#), hash_tool_args(r#"{"a":2}"#));
        // Non-JSON still hashes deterministically.
        assert_eq!(hash_tool_args("ls -la"), hash_tool_args("ls -la"));
    }

    #[test]
    fn ttft_from_first_token_event() {
        let mut sp = base_span(vec![kv_str("gen_ai.request.model", "m")]);
        sp.events.push(Event {
            name: "gen_ai.content.first_token".into(),
            time_unix_nano: 1_750,
            ..Default::default()
        });
        assert_eq!(normalize_span(&sp).unwrap().ttft_ns, Some(750));
    }

    #[test]
    fn no_ttft_for_non_streaming_spans() {
        let sp = base_span(vec![kv_str("gen_ai.request.model", "m")]);
        assert_eq!(normalize_span(&sp).unwrap().ttft_ns, None);
    }

    #[test]
    fn error_status_and_unknown_spans() {
        let mut sp = base_span(vec![kv_str("http.method", "GET")]);
        sp.status = Some(Status {
            code: 2,
            message: "boom".into(),
        });
        let s = normalize_span(&sp).unwrap();
        assert_eq!(s.kind, SpanKind::Other);
        assert!(s.is_error());
    }

    #[test]
    fn malformed_ids_are_dropped_and_zero_parent_is_none() {
        let mut sp = base_span(vec![]);
        sp.trace_id = vec![1; 3];
        assert!(normalize_span(&sp).is_none());

        let mut sp = base_span(vec![]);
        sp.parent_span_id = vec![0; 8];
        assert_eq!(normalize_span(&sp).unwrap().parent_span_id, None);
    }
}
