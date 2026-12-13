# Changelog

All notable changes to Vernier are listed here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the version numbers
follow [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

While Vernier is at 0.x, a minor release (0.1 to 0.2) may contain breaking
changes. They are marked **Breaking** below.

## [0.2.0] - 2026-12-13

### Added

- `retry_storm` detector. It flags a trace when 3 or more calls in a row to the
  same model or tool fail under one parent span. Like `tool_loop`, it regresses
  only when the candidate is flagged in a larger share of traces than the
  baseline. It warns by default; set `mode` and `min_failures` under
  `[detectors.retry_storm]` in `vernier.toml`
  ([#4](https://github.com/TanayMjoshi/Vernier/pull/4)).
- The terminal and markdown reports have a `retry_storm` section.
- `examples/fake_agent.py --retry-rate` injects retry storms for demos. Runs
  without the flag produce the same traces as before.

### Changed

- **Breaking, Rust library API only:** `gate::LoopResult` is now the generic
  `gate::DetectorResult<F>`, `gate::GateReport` has a new `retry_storm` field
  and `trace::TraceSummary` has a new `calls` field. The command line is
  unchanged.

### Fixed

- The README's example output named the wrong tool (`web_search` instead of
  `get_weather`).

### Upgrading from 0.1.0

- The run file format is unchanged: a baseline recorded with 0.1.0 can be gated
  with 0.2.0, and a `vernier.toml` written by 0.1.0's `vernier init` still
  loads.
- Vernier rejects config keys it does not know, so a `vernier.toml` with a
  `[detectors.retry_storm]` section needs 0.2.0 or later.

## [0.1.0] - 2026-12-13

First release.

### Added

- `vernier record`, `gate`, `diff` and `init`.
- An OTLP/HTTP receiver (protobuf, JSON, gzip) that wraps your test command and
  points its exporter at Vernier through the `OTEL_EXPORTER_OTLP_*` variables.
- Attribute normalization for OpenTelemetry GenAI, OpenInference and
  OpenLLMetry keys.
- Zstd-compressed Parquet run files with the git SHA and timestamp in their
  metadata.
- Metrics `tokens_per_trace`, `steps_per_trace`, `error_rate`, `duration_ms` and
  `ttft_ms`, compared with a deterministic bootstrap confidence interval and
  minimum sample sizes.
- `tool_loop` detector: identical repeated calls and `A → B → A → B`
  alternation.
- Terminal and markdown reports, with the markdown report added to the GitHub
  job summary.
- `examples/fake_agent.py`, a stdlib-only fake agent for demos and end-to-end
  tests.
- Prebuilt binaries for Linux (x86_64, arm64), macOS (Intel, Apple Silicon) and
  Windows (x86_64), published with `SHA256SUMS`.
- `install.sh`, a one-line installer that verifies the download's SHA-256.
- A GitHub Action (`uses: TanayMjoshi/Vernier@v0.1.0`) with `gate`, `record`
  and `diff` modes.

[0.2.0]: https://github.com/TanayMjoshi/Vernier/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/TanayMjoshi/Vernier/releases/tag/v0.1.0
