use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand};

use vernier::config::{Config, DEFAULT_TOML};
use vernier::gate::{GateReport, Verdict, evaluate};
use vernier::span::NormalizedSpan;
use vernier::{report, runner, storage, trace};

/// Exit code for "the gate found a regression".
const EXIT_REGRESSION: u8 = 1;
/// Exit code for "vernier itself failed" (bad flags, unreadable files, ...).
const EXIT_ERROR: u8 = 2;

#[derive(Parser)]
#[command(
    name = "vernier",
    version,
    about = "Catch agent behaviour regressions in CI from plain OpenTelemetry traces"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run a command and save every span it exports to a Parquet run file.
    ///
    /// Example: vernier record --out baselines/main.parquet -- pytest evals/
    Record {
        /// Where to write the run file.
        #[arg(long, short)]
        out: PathBuf,
        #[command(flatten)]
        wrap: WrapArgs,
    },
    /// Run a command, then compare its traces against a baseline run file.
    ///
    /// Exit codes: 0 pass, 1 regression, 2 vernier error. If the command
    /// itself fails and there is no regression, its exit code is passed on.
    Gate {
        /// Baseline run file, usually recorded on your main branch.
        #[arg(long, short)]
        baseline: PathBuf,
        /// Also save the candidate run here (handy as a CI artifact).
        #[arg(long)]
        save_candidate: Option<PathBuf>,
        #[command(flatten)]
        report: ReportArgs,
        #[command(flatten)]
        wrap: WrapArgs,
    },
    /// Compare two existing run files without running anything.
    Diff {
        baseline: PathBuf,
        candidate: PathBuf,
        #[command(flatten)]
        report: ReportArgs,
    },
    /// Write a commented vernier.toml with the default settings.
    Init {
        #[arg(default_value = "vernier.toml")]
        path: PathBuf,
        /// Overwrite an existing file.
        #[arg(long)]
        force: bool,
    },
}

#[derive(Args)]
struct WrapArgs {
    /// Keep listening this long after the command exits, for late exports.
    #[arg(long, default_value_t = 250)]
    drain_ms: u64,
    /// The command to run, after `--`.
    #[arg(last = true, required = true)]
    command: Vec<String>,
}

#[derive(Args)]
struct ReportArgs {
    /// Config file. Defaults to ./vernier.toml if it exists.
    #[arg(long, short)]
    config: Option<PathBuf>,
    /// Write the markdown report to this file (e.g. for a PR comment).
    #[arg(long)]
    markdown_out: Option<PathBuf>,
    /// Fail when a metric has too few samples, instead of warning.
    #[arg(long)]
    strict: bool,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("vernier: error: {e:#}");
            ExitCode::from(EXIT_ERROR)
        }
    }
}

fn run(cli: Cli) -> Result<ExitCode> {
    match cli.command {
        Command::Record { out, wrap } => {
            let (mut spans, child_code) = record(&wrap)?;
            let meta = storage::write_run(&out, &mut spans, git_sha())?;
            eprintln!(
                "vernier: wrote {} spans in {} traces to {}",
                spans.len(),
                meta.trace_count,
                out.display()
            );
            Ok(ExitCode::from(clamp(child_code)))
        }
        Command::Gate {
            baseline,
            save_candidate,
            report,
            wrap,
        } => {
            // Load config and baseline first, so a typo fails fast instead of
            // after a ten-minute test suite.
            let cfg = load_config(&report)?;
            let base = storage::read_run(&baseline)?;
            let (mut spans, child_code) = record(&wrap)?;
            if let Some(path) = &save_candidate {
                storage::write_run(path, &mut spans, git_sha())?;
                eprintln!("vernier: saved candidate run to {}", path.display());
            }
            let r = evaluate(&base.spans, &spans, &cfg);
            emit(&r, &report)?;
            Ok(exit_for(&r, child_code))
        }
        Command::Diff {
            baseline,
            candidate,
            report,
        } => {
            let cfg = load_config(&report)?;
            let base = storage::read_run(&baseline)?;
            let cand = storage::read_run(&candidate)?;
            let r = evaluate(&base.spans, &cand.spans, &cfg);
            emit(&r, &report)?;
            Ok(exit_for(&r, 0))
        }
        Command::Init { path, force } => {
            if path.exists() && !force {
                anyhow::bail!(
                    "{} already exists (use --force to overwrite)",
                    path.display()
                );
            }
            std::fs::write(&path, DEFAULT_TOML)
                .with_context(|| format!("writing {}", path.display()))?;
            eprintln!("vernier: wrote {}", path.display());
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn record(wrap: &WrapArgs) -> Result<(Vec<NormalizedSpan>, i32)> {
    let rt = tokio::runtime::Runtime::new()?;
    let outcome = rt.block_on(runner::run_wrapped(
        &wrap.command,
        Duration::from_millis(wrap.drain_ms),
    ))?;
    let c = outcome.collected;
    let agent_traces = trace::summarize(&c.spans).len();
    eprintln!(
        "vernier: received {} spans in {} export requests ({} agent traces)",
        c.spans.len(),
        c.requests,
        agent_traces
    );
    if c.rejected > 0 {
        eprintln!(
            "vernier: warning: {} export requests could not be decoded",
            c.rejected
        );
    }
    if c.spans.is_empty() {
        eprintln!(
            "vernier: warning: no spans received. Vernier only sees traces exported over OTLP/HTTP.\n\
             \x20 Check that your code configures an OTLP HTTP span exporter (for Python:\n\
             \x20 opentelemetry-exporter-otlp-proto-http) and does not hard-code an endpoint,\n\
             \x20 so it picks up OTEL_EXPORTER_OTLP_ENDPOINT. See the README quickstart."
        );
    } else if agent_traces == 0 {
        eprintln!(
            "vernier: warning: spans arrived, but none look like LLM, tool or agent spans.\n\
             \x20 Vernier recognises OpenTelemetry GenAI, OpenInference and OpenLLMetry attributes."
        );
    }
    Ok((c.spans, outcome.exit_code))
}

fn load_config(args: &ReportArgs) -> Result<Config> {
    let mut cfg = Config::load(args.config.as_deref())?;
    if args.strict {
        cfg.gate.strict = true;
    }
    Ok(cfg)
}

fn emit(r: &GateReport, args: &ReportArgs) -> Result<()> {
    print!("{}", report::terminal(r));
    let md = report::markdown(r);
    if let Some(path) = &args.markdown_out {
        std::fs::write(path, &md).with_context(|| format!("writing {}", path.display()))?;
    }
    // On GitHub Actions, also show the report on the job summary page.
    if let Some(summary) = std::env::var_os("GITHUB_STEP_SUMMARY") {
        append(Path::new(&summary), &md)?;
    }
    Ok(())
}

fn append(path: &Path, text: &str) -> Result<()> {
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    f.write_all(text.as_bytes())?;
    Ok(())
}

fn exit_for(r: &GateReport, child_code: i32) -> ExitCode {
    if r.verdict == Verdict::Fail {
        ExitCode::from(EXIT_REGRESSION)
    } else {
        ExitCode::from(clamp(child_code))
    }
}

fn clamp(code: i32) -> u8 {
    u8::try_from(code).unwrap_or(1)
}

/// The commit being tested, from CI environment variables or git.
fn git_sha() -> Option<String> {
    for var in ["GITHUB_SHA", "CI_COMMIT_SHA", "BUILDKITE_COMMIT"] {
        if let Ok(v) = std::env::var(var)
            && !v.is_empty()
        {
            return Some(v);
        }
    }
    let out = std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
        .filter(|s| !s.is_empty())
}
