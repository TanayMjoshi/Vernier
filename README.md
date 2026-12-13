# Vernier

**Catch AI agent behaviour regressions in CI, from the OpenTelemetry traces you already emit.**

You changed a prompt, bumped a model or refactored a tool, and your evals still pass.
But the agent now burns 40% more tokens, takes two extra steps per task, or calls
`web_search` with the same arguments four times in a row. Output-grading tools
don't see that. Vernier does.

```text
$ vernier gate --baseline baselines/main.parquet -- pytest evals/

metric            stat  baseline  candidate  delta   95% CI             status
tokens_per_trace  mean  4034      5917       +46.7%  [+34.6%, +58.9%]   REGRESSED
steps_per_trace   mean  7.1       8.8        +23.4%  [+9.9%, +38.3%]    REGRESSED
error_rate        mean  0.0%      0.0%       +0.0pp  [+0.0pp, +0.0pp]   ok
duration_ms       p95   5035      7620       +51.3%  [+29.5%, +77.1%]   REGRESSED (warn)

tool_loop: 16/60 candidate traces loop (baseline 0/60): REGRESSED
  trace 174907806c5d14842eea9771503c14af: get_weather called 4x in a row with identical arguments

retry_storm: 0/60 candidate traces have a retry storm (baseline 0/60): ok

result: FAIL
```

- **No SDK, no account, no test rewrites.** Vernier wraps your test command, runs a
  throwaway OTLP/HTTP receiver on localhost and points your OpenTelemetry exporter
  at it through the standard `OTEL_EXPORTER_OTLP_*` variables.
- **Works with the instrumentation you have.** OpenTelemetry GenAI semantic
  conventions, OpenInference (Arize Phoenix) and OpenLLMetry (Traceloop) attributes
  are all normalized to one schema.
- **Doesn't cry wolf.** Each metric is compared with a deterministic bootstrap
  confidence interval and minimum sample sizes. In our test, 30 reruns of an
  unchanged fake agent produced 0 false failures, and a +20% token increase was
  caught in 10 of 10 runs.
- **Fails on signals that are actually stable.** Tokens, step counts, error rate and
  tool loops fail the build. Latency against live model APIs is too noisy for that,
  and a burst of failed calls is often the provider's fault, so latency and retry
  storms only warn by default.

Vernier sits next to output-quality tools like promptfoo or DeepEval, not instead of
them: they check *what* the agent answered, Vernier checks *how* it got there.

> Status: v0.2, early. The run file format may still change. Feedback and issues welcome.

## Install

Linux and macOS (also Windows under Git Bash):

```bash
curl -fsSL https://raw.githubusercontent.com/TanayMjoshi/Vernier/main/install.sh | sh
```

This installs a single static binary to `~/.local/bin` after checking its SHA-256.
Set `VERNIER_VERSION=v0.2.0` to pin a release or `VERNIER_INSTALL_DIR` to change the
location. You can also download an archive for your platform from
[Releases](https://github.com/TanayMjoshi/Vernier/releases) (Windows: the `.zip`), or
build from source with `cargo install --git https://github.com/TanayMjoshi/Vernier`.

## Try it in 30 seconds (no API keys)

The repo ships a stdlib-only fake agent that emits realistic agent traces:

```bash
git clone https://github.com/TanayMjoshi/Vernier && cd Vernier

# 1. Record a baseline
vernier record --out base.parquet -- python3 examples/fake_agent.py --seed 1

# 2. Same behaviour, different randomness: passes
vernier gate --baseline base.parquet -- python3 examples/fake_agent.py --seed 2

# 3. Inject token bloat and tool loops: fails with exit code 1
vernier gate --baseline base.parquet -- \
  python3 examples/fake_agent.py --seed 3 --token-scale 1.4 --loop-rate 0.1
```

## Use it on your own suite

Vernier sees whatever your code exports over **OTLP/HTTP**. For a Python suite:

```bash
pip install opentelemetry-sdk opentelemetry-exporter-otlp-proto-http \
            openinference-instrumentation-openai   # or any OpenInference / OpenLLMetry instrumentor
```

```python
# conftest.py
import pytest
from opentelemetry import trace
from opentelemetry.sdk.trace import TracerProvider
from opentelemetry.sdk.trace.export import BatchSpanProcessor
from opentelemetry.exporter.otlp.proto.http.trace_exporter import OTLPSpanExporter
from openinference.instrumentation.openai import OpenAIInstrumentor

provider = TracerProvider()
# No endpoint argument: the exporter reads OTEL_EXPORTER_OTLP_ENDPOINT, which vernier sets.
provider.add_span_processor(BatchSpanProcessor(OTLPSpanExporter()))
trace.set_tracer_provider(provider)
OpenAIInstrumentor().instrument(tracer_provider=provider)

tracer = trace.get_tracer("evals")

@pytest.fixture(autouse=True)
def one_trace_per_test(request):
    # Vernier compares per-trace numbers, so make each test case one trace.
    with tracer.start_as_current_span(request.node.nodeid):
        yield
```

Then:

```bash
vernier record --out baselines/main.parquet -- pytest evals/
vernier gate --baseline baselines/main.parquet -- pytest evals/
```

If Vernier reports `no spans received`, your exporter is either not OTLP/HTTP or has
a hard-coded endpoint.

### In GitHub Actions

The simplest setup: record a baseline on `main`, commit it, and gate every PR.

```yaml
# .github/workflows/agent-evals.yml
on: pull_request
jobs:
  vernier:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - uses: actions/setup-python@v5
        with: { python-version: "3.12" }
      - run: pip install -r requirements.txt
      - uses: TanayMjoshi/Vernier@v0.2.0
        with:
          baseline: baselines/main.parquet
          command: pytest evals/
```

The report shows up on the job summary page, with collapsible details for every
flagged trace, and is also written to `vernier-report.md` (output `report`) if you
want to post it as a PR comment.

| Input | Default | |
|---|---|---|
| `command` | | Command that runs your suite (gate, record) |
| `mode` | `gate` | `gate`, `record` or `diff` |
| `baseline` | | Baseline run file (gate, diff) |
| `candidate` | | Candidate run file (diff) |
| `out` | `vernier-run.parquet` | Where `record` writes |
| `save-candidate` | | Also save the candidate run during `gate` |
| `config` | `./vernier.toml` if present | Config file |
| `markdown-out` | `vernier-report.md` | Markdown report path |
| `strict` | `false` | Fail on "too few samples" |
| `args` | | Extra flags for vernier |
| `working-directory` | `.` | Where to run |
| `version` | the action's tag, else latest | Vernier release to install |

To refresh the baseline, run the action with `mode: record` and
`out: baselines/main.parquet` on `main`, then commit the file.

## Commands

| Command | What it does |
|---|---|
| `vernier record --out run.parquet -- <cmd>` | Run `<cmd>`, save its spans to a Parquet run file |
| `vernier gate --baseline base.parquet -- <cmd>` | Run `<cmd>` and compare against the baseline |
| `vernier diff base.parquet cand.parquet` | Compare two existing run files |
| `vernier init` | Write a commented `vernier.toml` with the defaults |

Useful flags: `--config`, `--markdown-out`, `--save-candidate`, `--strict`
(treat "too few samples" as a failure), `--drain-ms`.

**Exit codes:** `0` pass, `1` regression, `2` Vernier error. If the wrapped command
fails and there is no regression, its exit code is passed through.

## What gets measured

A **trace** is one agent run. Traces without any LLM, tool or agent span are ignored.

| Metric | Per trace | Default |
|---|---|---|
| `tokens_per_trace` | input + output tokens over LLM spans | fail at +15% |
| `steps_per_trace` | LLM calls + tool calls | fail at +20% |
| `error_rate` | share of traces with an error span | fail at +5 points |
| `duration_ms` | first span start to last span end | warn at +25% |
| `ttft_ms` | time to first token, per streaming LLM call | warn at +25%, `n/a` without streaming |

**When is something a regression?** Vernier resamples both runs 2,000 times
(with a fixed seed, so the verdict is reproducible) to get a 95% confidence interval
for the change. A metric regresses only if the measured increase is above tolerance
**and** the interval's lower bound is above zero. With fewer than 20 traces per run
(50 for p95/p99) a metric reports `too few samples` and warns instead of failing.

**Tool loops.** `tool_loop` flags a trace when the same tool is called with identical
arguments 3+ times in a row (LLM calls in between don't break the run), or when two
calls alternate `A → B → A → B`. Arguments are compared by a hash of canonicalized
JSON. It fails only if the candidate loops in a larger share of traces than the
baseline, so a tool that legitimately polls won't break every PR.

**Retry storms.** `retry_storm` flags a trace when 3+ calls in a row to the same
model or tool fail under one parent span. A call fails when its span status is
`ERROR`. Tool calls and LLM calls are counted separately, so
`search fails → LLM reads the error → search fails → …` is one streak; a
successful call of the same kind, or a call to a different model or tool, ends it.
Arguments are ignored: retrying with tweaked arguments and still failing counts.
Calls that overlap in time are a parallel fan-out, not retries, and don't count.
Like `tool_loop`, it compares the share of flagged traces against the baseline.

```toml
[detectors.retry_storm]
mode = "warn"       # "fail" to break the build, "off" to skip
min_failures = 3    # failing calls in a row
```

It warns by default because, against live APIs, three failures in a row are often a
rate limit or an outage rather than something your change did. Two limits to know
about: Vernier only sees retries that are exported as separate spans (many SDKs
retry inside a single span), and a tool retried with *identical* arguments is
reported by both `tool_loop` and `retry_storm`.

To see one, add `--retry-rate 0.1` to the fake agent in the quickstart.

All thresholds live in [`vernier.example.toml`](vernier.example.toml).

## Supported attributes

| Field | Keys, first match wins |
|---|---|
| model | `gen_ai.request.model`, `llm.model_name`, `gen_ai.response.model` |
| input tokens | `gen_ai.usage.input_tokens`, `llm.token_count.prompt`, `gen_ai.usage.prompt_tokens` |
| output tokens | `gen_ai.usage.output_tokens`, `llm.token_count.completion`, `gen_ai.usage.completion_tokens` |
| span kind | `gen_ai.operation.name`, `openinference.span.kind`, `traceloop.span.kind`, else inferred |
| tool name | `gen_ai.tool.name`, `tool.name`, `traceloop.entity.name`, span name |
| tool args | `gen_ai.tool.call.arguments`, `input.value`, `traceloop.entity.input` |
| TTFT | `gen_ai.server.time_to_first_token`, or a span event named `*first_token*` |

Missing your library's keys? It is usually a one-line change in
[`src/normalize.rs`](src/normalize.rs); issues and PRs welcome.

## Run files

Each run is one Zstd-compressed Parquet file, sorted by `(trace_id, start_time_ns)`,
with the git SHA and timestamp in its metadata. Any Parquet tool can read it:

```bash
duckdb -c "select model, sum(input_tokens + output_tokens) from 'base.parquet' group by 1"
```

## How it works

```text
your test command --OTLP/HTTP--> ingest --> normalize --> storage (Parquet)
                                                              |
                          report <-- gate <-- stats + detectors <-- per-trace summaries
```

Each box is one module in [`src/`](src), and each file opens with a comment
explaining its design choices.

## Roadmap

- More detectors: `step_explosion`
- JUnit XML output
- `vernier serve`: a long-running collector with a write-ahead log, for baselines
  built from production traffic

## License

Licensed under the [Apache License 2.0](LICENSE).
