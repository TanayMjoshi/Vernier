#!/usr/bin/env python3
"""A fake agent suite that emits OTLP traces, using only the Python stdlib.

It lets you try Vernier without API keys or an OpenTelemetry install, and it
is what Vernier's own end-to-end tests run. Each "run" is one trace shaped
like a real agent trajectory: an agent span wrapping alternating LLM calls
and tool calls.

    vernier record --out base.parquet -- python3 examples/fake_agent.py
    vernier gate --baseline base.parquet -- python3 examples/fake_agent.py --token-scale 1.4

Flags let you inject the regressions Vernier is built to catch:
token bloat, extra steps, tool-call loops, retry storms and errors.
"""

import argparse
import json
import os
import random
import urllib.request

TOOLS = ["web_search", "read_file", "run_sql", "get_weather", "calculator"]


def attr(key, value):
    if isinstance(value, bool):
        return {"key": key, "value": {"boolValue": value}}
    if isinstance(value, int):
        # OTLP JSON encodes 64-bit ints as strings.
        return {"key": key, "value": {"intValue": str(value)}}
    return {"key": key, "value": {"stringValue": str(value)}}


class Trace:
    def __init__(self, rng, convention, start_ns):
        self.rng = rng
        self.convention = convention
        self.trace_id = "%032x" % rng.getrandbits(128)
        self.spans = []
        self.clock = start_ns

    def _span_id(self):
        return "%016x" % self.rng.getrandbits(64)

    def add(self, name, attrs, duration_ms, parent=None, error=False, events=None):
        span_id = self._span_id()
        start = self.clock
        end = start + int(duration_ms * 1e6)
        self.clock = end + 1_000_000
        span = {
            "traceId": self.trace_id,
            "spanId": span_id,
            "name": name,
            "kind": 1,
            "startTimeUnixNano": str(start),
            "endTimeUnixNano": str(end),
            "attributes": attrs,
            "status": {"code": 2, "message": "tool failed"} if error else {"code": 1},
        }
        if parent:
            span["parentSpanId"] = parent
        if events:
            span["events"] = [
                {"name": n, "timeUnixNano": str(start + int(off_ms * 1e6))} for n, off_ms in events
            ]
        self.spans.append(span)
        return span_id

    def llm(self, parent, model, tokens_in, tokens_out, streaming):
        if self.convention == "openinference":
            attrs = [
                attr("openinference.span.kind", "LLM"),
                attr("llm.model_name", model),
                attr("llm.token_count.prompt", tokens_in),
                attr("llm.token_count.completion", tokens_out),
            ]
        else:
            attrs = [
                attr("gen_ai.operation.name", "chat"),
                attr("gen_ai.request.model", model),
                attr("gen_ai.usage.input_tokens", tokens_in),
                attr("gen_ai.usage.output_tokens", tokens_out),
            ]
        duration = self.rng.uniform(300, 1200)
        events = [("gen_ai.content.first_token", duration * 0.2)] if streaming else None
        return self.add("chat " + model, attrs, duration, parent, events=events)

    def tool(self, parent, name, args, error=False):
        args_json = json.dumps(args)
        if self.convention == "openinference":
            attrs = [
                attr("openinference.span.kind", "TOOL"),
                attr("tool.name", name),
                attr("input.value", args_json),
            ]
            span_name = name
        else:
            attrs = [
                attr("gen_ai.operation.name", "execute_tool"),
                attr("gen_ai.tool.name", name),
                attr("gen_ai.tool.call.arguments", args_json),
            ]
            span_name = "execute_tool " + name
        return self.add(span_name, attrs, self.rng.uniform(20, 200), parent, error=error)


def build_run(rng, i, a):
    t = Trace(rng, a.convention, start_ns=1_700_000_000_000_000_000 + i * 60_000_000_000)
    if a.convention == "openinference":
        agent_attrs = [attr("openinference.span.kind", "AGENT")]
    else:
        agent_attrs = [attr("gen_ai.operation.name", "invoke_agent")]
    agent = t.add("invoke_agent support_bot", agent_attrs, 1)

    steps = rng.randint(2, 4) + a.extra_steps
    for s in range(steps):
        tokens_in = int(rng.gauss(900, 120) * a.token_scale)
        tokens_out = int(rng.gauss(150, 30) * a.token_scale)
        t.llm(agent, a.model, max(tokens_in, 1), max(tokens_out, 1), a.streaming)
        tool = rng.choice(TOOLS)
        args = {"query": "q%d-%d" % (i, s), "limit": rng.randint(1, 10)}
        failed = rng.random() < a.error_rate
        t.tool(agent, tool, args, error=failed)
        if rng.random() < a.loop_rate:
            # The classic loop: the model keeps re-issuing the identical call.
            for _ in range(3):
                t.llm(agent, a.model, 400, 40, a.streaming)
                t.tool(agent, tool, args)
        # Checked before drawing a random number, so that runs without
        # --retry-rate produce exactly the same traces as they always did.
        if a.retry_rate > 0 and rng.random() < a.retry_rate:
            # A retry storm: the tool keeps failing and the model keeps
            # trying it again, tweaking the arguments each time (so this is
            # not a tool loop).
            for attempt in range(3):
                t.llm(agent, a.model, 400, 40, a.streaming)
                t.tool(agent, tool, dict(args, attempt=attempt), error=True)
    # Final answer.
    t.llm(agent, a.model, int(600 * a.token_scale), int(200 * a.token_scale), a.streaming)
    return t.spans


def export(endpoint, spans):
    body = {
        "resourceSpans": [
            {
                "resource": {"attributes": [attr("service.name", "fake-agent")]},
                "scopeSpans": [{"scope": {"name": "fake_agent"}, "spans": spans}],
            }
        ]
    }
    req = urllib.request.Request(
        endpoint,
        data=json.dumps(body).encode(),
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    # Bypass any HTTP proxy from the environment: the receiver is local.
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    with opener.open(req, timeout=10) as resp:
        resp.read()


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--runs", type=int, default=60, help="number of agent runs (traces)")
    p.add_argument("--seed", type=int, default=1)
    p.add_argument("--convention", choices=["genai", "openinference"], default="genai")
    p.add_argument("--model", default="gpt-4o-mini")
    p.add_argument("--token-scale", type=float, default=1.0, help="multiply token usage")
    p.add_argument("--extra-steps", type=int, default=0, help="extra LLM+tool steps per run")
    p.add_argument("--loop-rate", type=float, default=0.0, help="chance per step of a 3x identical tool loop")
    p.add_argument("--error-rate", type=float, default=0.0, help="chance per tool call of failing")
    p.add_argument("--retry-rate", type=float, default=0.0, help="chance per step of 3 failed retries of one tool")
    p.add_argument("--streaming", action="store_true", help="emit first-token events (TTFT)")
    a = p.parse_args()

    endpoint = os.environ.get("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT")
    if not endpoint:
        base = os.environ.get("OTEL_EXPORTER_OTLP_ENDPOINT", "http://127.0.0.1:4318")
        endpoint = base.rstrip("/") + "/v1/traces"

    rng = random.Random(a.seed)
    batch = []
    for i in range(a.runs):
        batch.extend(build_run(rng, i, a))
        if len(batch) >= 200:
            export(endpoint, batch)
            batch = []
    if batch:
        export(endpoint, batch)
    print("fake_agent: exported %d runs to %s" % (a.runs, endpoint))


if __name__ == "__main__":
    main()
