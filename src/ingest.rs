//! A minimal OTLP/HTTP receiver that lives only as long as one wrapped command.
//!
//! It accepts `POST /v1/traces` in both encodings the OTLP spec allows over
//! HTTP: binary protobuf (`application/x-protobuf`, the default of most SDKs)
//! and JSON (`application/json`), optionally gzip-compressed. Spans are
//! normalized on arrival and buffered in memory; when the command exits the
//! buffer is handed to the storage layer.
//!
//! Holding everything in memory is fine for a CI run (tens of thousands of
//! spans at most). The Week 2 daemon will replace the `Vec` with a WAL plus
//! MemTable so it can run indefinitely and survive crashes.

use std::io::Read;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use opentelemetry_proto::tonic::collector::trace::v1::{
    ExportTraceServiceRequest, ExportTraceServiceResponse,
};
use prost::Message;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::normalize::normalize_request;
use crate::span::NormalizedSpan;

/// Exporters batch spans, but a single request can still be large.
const MAX_BODY_BYTES: usize = 64 * 1024 * 1024;

#[derive(Default)]
struct Collector {
    spans: Mutex<Vec<NormalizedSpan>>,
    requests: AtomicUsize,
    rejected: AtomicUsize,
}

/// What the receiver collected over its lifetime.
#[derive(Debug, Default)]
pub struct Collected {
    pub spans: Vec<NormalizedSpan>,
    /// Successful `/v1/traces` requests.
    pub requests: usize,
    /// Requests we could not decode.
    pub rejected: usize,
}

pub struct Receiver {
    pub addr: SocketAddr,
    collector: Arc<Collector>,
    shutdown: oneshot::Sender<()>,
    server: JoinHandle<std::io::Result<()>>,
}

impl Receiver {
    /// Bind and start serving. Pass port 0 to let the OS pick a free port,
    /// so parallel CI jobs on one machine never collide.
    pub async fn start(bind: SocketAddr) -> Result<Receiver> {
        let collector = Arc::new(Collector::default());
        let app = Router::new()
            .route("/v1/traces", post(traces))
            // Accept and discard metrics and logs so SDKs that export all
            // three signals to the same endpoint don't log errors.
            .route("/v1/metrics", post(discard))
            .route("/v1/logs", post(discard))
            .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
            .with_state(collector.clone());

        let listener = tokio::net::TcpListener::bind(bind)
            .await
            .with_context(|| format!("binding OTLP receiver on {bind}"))?;
        let addr = listener.local_addr()?;
        let (tx, rx) = oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    let _ = rx.await;
                })
                .await
        });
        Ok(Receiver {
            addr,
            collector,
            shutdown: tx,
            server,
        })
    }

    pub fn endpoint(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Stop accepting connections, let in-flight requests finish, and return
    /// everything collected.
    pub async fn stop(self) -> Result<Collected> {
        let _ = self.shutdown.send(());
        self.server.await??;
        let c = Arc::try_unwrap(self.collector)
            .map_err(|_| anyhow::anyhow!("receiver still has open handles"))?;
        Ok(Collected {
            spans: c.spans.into_inner().unwrap_or_else(|e| e.into_inner()),
            requests: c.requests.into_inner(),
            rejected: c.rejected.into_inner(),
        })
    }
}

fn is_json(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.starts_with("application/json"))
}

fn decompress(headers: &HeaderMap, body: Bytes) -> Result<Bytes, String> {
    let encoding = headers
        .get(header::CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    match encoding {
        "" | "identity" => Ok(body),
        "gzip" => {
            let mut out = Vec::new();
            flate2::read::GzDecoder::new(&body[..])
                .read_to_end(&mut out)
                .map_err(|e| format!("invalid gzip body: {e}"))?;
            Ok(out.into())
        }
        other => Err(format!("unsupported Content-Encoding: {other}")),
    }
}

async fn traces(State(c): State<Arc<Collector>>, headers: HeaderMap, body: Bytes) -> Response {
    let json = is_json(&headers);
    let decoded = decompress(&headers, body).and_then(|body| {
        if json {
            serde_json::from_slice::<ExportTraceServiceRequest>(&body)
                .map_err(|e| format!("invalid OTLP JSON: {e}"))
        } else {
            ExportTraceServiceRequest::decode(body)
                .map_err(|e| format!("invalid OTLP protobuf: {e}"))
        }
    });
    let req = match decoded {
        Ok(r) => r,
        Err(msg) => {
            c.rejected.fetch_add(1, Ordering::Relaxed);
            eprintln!("vernier: rejected OTLP request: {msg}");
            return (StatusCode::BAD_REQUEST, msg).into_response();
        }
    };

    let spans = normalize_request(&req);
    c.spans
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .extend(spans);
    c.requests.fetch_add(1, Ordering::Relaxed);

    // Reply in the same encoding we were sent, as the OTLP spec requires.
    let resp = ExportTraceServiceResponse::default();
    if json {
        let body = serde_json::to_vec(&resp).unwrap_or_else(|_| b"{}".to_vec());
        ([(header::CONTENT_TYPE, "application/json")], body).into_response()
    } else {
        (
            [(header::CONTENT_TYPE, "application/x-protobuf")],
            resp.encode_to_vec(),
        )
            .into_response()
    }
}

async fn discard(headers: HeaderMap) -> Response {
    // An empty protobuf message encodes to zero bytes.
    if is_json(&headers) {
        ([(header::CONTENT_TYPE, "application/json")], "{}").into_response()
    } else {
        (
            [(header::CONTENT_TYPE, "application/x-protobuf")],
            Vec::<u8>::new(),
        )
            .into_response()
    }
}
