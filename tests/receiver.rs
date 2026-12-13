//! Integration tests for the OTLP/HTTP receiver, speaking raw HTTP/1.1 over a
//! TCP socket so the tests exercise exactly the bytes an SDK would send.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};

use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use opentelemetry_proto::tonic::common::v1::{AnyValue, KeyValue, any_value::Value};
use opentelemetry_proto::tonic::trace::v1::{ResourceSpans, ScopeSpans, Span};
use prost::Message;
use vernier::ingest::Receiver;
use vernier::span::SpanKind;

fn kv(k: &str, v: Value) -> KeyValue {
    KeyValue {
        key: k.into(),
        value: Some(AnyValue { value: Some(v) }),
        ..Default::default()
    }
}

fn request(trace_byte: u8) -> ExportTraceServiceRequest {
    let span = Span {
        trace_id: vec![trace_byte; 16],
        span_id: vec![1; 8],
        name: "chat gpt-4o".into(),
        start_time_unix_nano: 1_000,
        end_time_unix_nano: 2_000,
        attributes: vec![
            kv("gen_ai.operation.name", Value::StringValue("chat".into())),
            kv("gen_ai.request.model", Value::StringValue("gpt-4o".into())),
            kv("gen_ai.usage.input_tokens", Value::IntValue(11)),
        ],
        ..Default::default()
    };
    ExportTraceServiceRequest {
        resource_spans: vec![ResourceSpans {
            scope_spans: vec![ScopeSpans {
                spans: vec![span],
                ..Default::default()
            }],
            ..Default::default()
        }],
    }
}

/// Send one POST and return (status code, raw response).
fn post(addr: SocketAddr, path: &str, headers: &[(&str, &str)], body: &[u8]) -> (u16, String) {
    let mut s = TcpStream::connect(addr).unwrap();
    let mut req = format!(
        "POST {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    s.write_all(req.as_bytes()).unwrap();
    s.write_all(body).unwrap();
    let mut resp = Vec::new();
    s.read_to_end(&mut resp).unwrap();
    let text = String::from_utf8_lossy(&resp).into_owned();
    let code = text[9..12].parse().unwrap();
    (code, text)
}

fn gzip(data: &[u8]) -> Vec<u8> {
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    e.write_all(data).unwrap();
    e.finish().unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn accepts_protobuf_gzip_and_json() {
    let rx = Receiver::start("127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    let addr = rx.addr;

    let results = tokio::task::spawn_blocking(move || {
        let proto = request(1).encode_to_vec();
        let a = post(
            addr,
            "/v1/traces",
            &[("Content-Type", "application/x-protobuf")],
            &proto,
        );

        let gz = gzip(&request(2).encode_to_vec());
        let b = post(
            addr,
            "/v1/traces",
            &[
                ("Content-Type", "application/x-protobuf"),
                ("Content-Encoding", "gzip"),
            ],
            &gz,
        );

        // OTLP JSON: hex ids, camelCase, 64-bit ints as strings.
        let json = format!(
            r#"{{"resourceSpans":[{{"scopeSpans":[{{"spans":[{{
                "traceId":"{}","spanId":"0202020202020202","name":"execute_tool search",
                "startTimeUnixNano":"5000","endTimeUnixNano":"9000",
                "attributes":[
                  {{"key":"gen_ai.operation.name","value":{{"stringValue":"execute_tool"}}}},
                  {{"key":"gen_ai.tool.call.arguments","value":{{"stringValue":"{{\"q\":1}}"}}}}
                ],
                "status":{{"code":2}}
            }}]}}]}}]}}"#,
            "03".repeat(16)
        );
        let c = post(
            addr,
            "/v1/traces",
            &[("Content-Type", "application/json")],
            json.as_bytes(),
        );

        let bad = post(
            addr,
            "/v1/traces",
            &[("Content-Type", "application/x-protobuf")],
            b"\xff\xff\xff",
        );
        let metrics = post(
            addr,
            "/v1/metrics",
            &[("Content-Type", "application/x-protobuf")],
            b"",
        );
        (a, b, c, bad, metrics)
    })
    .await
    .unwrap();

    let (a, b, c, bad, metrics) = results;
    assert_eq!(a.0, 200, "{}", a.1);
    assert!(a.1.contains("application/x-protobuf"));
    assert_eq!(b.0, 200, "{}", b.1);
    assert_eq!(c.0, 200, "{}", c.1);
    assert!(c.1.contains("application/json"));
    assert_eq!(bad.0, 400);
    assert_eq!(metrics.0, 200);

    let collected = rx.stop().await.unwrap();
    assert_eq!(collected.requests, 3);
    assert_eq!(collected.rejected, 1);
    let mut spans = collected.spans;
    spans.sort_by_key(|s| s.trace_id);
    assert_eq!(spans.len(), 3);
    assert_eq!(spans[0].kind, SpanKind::Llm);
    assert_eq!(spans[0].input_tokens, Some(11));
    assert_eq!(spans[1].trace_id, [2; 16]);
    assert_eq!(spans[2].kind, SpanKind::Tool);
    assert_eq!(spans[2].tool_name.as_deref(), Some("search"));
    assert_eq!(spans[2].duration_ns, 4000);
    assert!(spans[2].is_error());
}
