//! Wrap a child command: start a receiver, point the child's OpenTelemetry
//! SDK at it through standard environment variables, wait, collect.

use std::net::SocketAddr;
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::ingest::{Collected, Receiver};

pub struct Outcome {
    pub collected: Collected,
    /// The child's exit code (128 + signal number if it was killed).
    pub exit_code: i32,
}

/// Run `cmd`, capturing every OTLP/HTTP span it exports.
///
/// `drain` is how long to keep listening after the child exits, for exports
/// still in flight from grandchild processes. SDKs normally flush on exit, so
/// this is a safety margin, not something the common case waits on.
pub async fn run_wrapped(cmd: &[String], drain: Duration) -> Result<Outcome> {
    let Some((program, args)) = cmd.split_first() else {
        bail!("no command given; usage: vernier record --out run.parquet -- <command> [args...]");
    };

    let receiver = Receiver::start(SocketAddr::from(([127, 0, 0, 1], 0))).await?;
    let endpoint = receiver.endpoint();
    eprintln!("vernier: OTLP receiver listening on {endpoint}");

    let mut child = tokio::process::Command::new(program);
    child
        .args(args)
        // The standard OTel SDK variables. The signal-specific one wins over
        // the generic one in every SDK, so set both in case the user's
        // environment already sets OTEL_EXPORTER_OTLP_TRACES_ENDPOINT.
        .env("OTEL_EXPORTER_OTLP_ENDPOINT", &endpoint)
        .env(
            "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
            format!("{endpoint}/v1/traces"),
        )
        .env("OTEL_EXPORTER_OTLP_PROTOCOL", "http/protobuf")
        .env("OTEL_EXPORTER_OTLP_TRACES_PROTOCOL", "http/protobuf")
        .env("OTEL_TRACES_EXPORTER", "otlp")
        // Never let a corporate HTTP proxy intercept traffic to localhost.
        .env("NO_PROXY", with_localhost(std::env::var("NO_PROXY").ok()))
        .env("no_proxy", with_localhost(std::env::var("no_proxy").ok()))
        // For instrumentation that wants the endpoint without OTel's env rules.
        .env("VERNIER_OTLP_ENDPOINT", &endpoint);

    let status = child
        .status()
        .await
        .with_context(|| format!("failed to start `{program}`"))?;

    tokio::time::sleep(drain).await;
    let collected = receiver.stop().await?;
    Ok(Outcome {
        collected,
        exit_code: exit_code(status),
    })
}

fn with_localhost(existing: Option<String>) -> String {
    match existing {
        Some(v) if !v.is_empty() => format!("{v},127.0.0.1,localhost"),
        _ => "127.0.0.1,localhost".into(),
    }
}

fn exit_code(status: std::process::ExitStatus) -> i32 {
    if let Some(c) = status.code() {
        return c;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            return 128 + sig;
        }
    }
    1
}
