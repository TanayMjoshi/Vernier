//! End-to-end tests: run the real `vernier` binary around the stdlib-only
//! fake agent in `examples/fake_agent.py`. Skipped if python3 is missing.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_vernier");

fn python() -> Option<&'static str> {
    ["python3", "python"].into_iter().find(|p| {
        Command::new(p)
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
    })
}

fn fake_agent() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/fake_agent.py")
}

fn tmpdir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("vernier-cli-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn vernier(dir: &Path, args: &[&str]) -> Output {
    let out = Command::new(BIN)
        .args(args)
        .current_dir(dir)
        .env_remove("GITHUB_STEP_SUMMARY")
        .output()
        .unwrap();
    eprintln!(
        "--- vernier {args:?}\n{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

fn record(dir: &Path, py: &str, out: &str, agent_args: &[&str]) {
    let agent = fake_agent();
    let mut args = vec!["record", "--out", out, "--", py, agent.to_str().unwrap()];
    args.extend_from_slice(agent_args);
    assert!(vernier(dir, &args).status.success());
}

#[test]
fn record_then_gate_passes_on_noise_and_fails_on_regressions() {
    let Some(py) = python() else {
        eprintln!("python not found; skipping");
        return;
    };
    let dir = tmpdir("gate");
    record(&dir, py, "base.parquet", &["--seed", "1"]);
    assert!(dir.join("base.parquet").exists());

    // Same behaviour, different random seed: must pass.
    let agent = fake_agent();
    let agent = agent.to_str().unwrap();
    let ok = vernier(
        &dir,
        &[
            "gate",
            "--baseline",
            "base.parquet",
            "--",
            py,
            agent,
            "--seed",
            "2",
        ],
    );
    assert_eq!(ok.status.code(), Some(0));

    // Token bloat plus tool loops, emitted with OpenInference attributes.
    let bad = vernier(
        &dir,
        &[
            "gate",
            "--baseline",
            "base.parquet",
            "--markdown-out",
            "report.md",
            "--save-candidate",
            "cand.parquet",
            "--",
            py,
            agent,
            "--seed",
            "3",
            "--token-scale",
            "1.4",
            "--loop-rate",
            "0.1",
            "--convention",
            "openinference",
        ],
    );
    assert_eq!(bad.status.code(), Some(1));
    let md = std::fs::read_to_string(dir.join("report.md")).unwrap();
    assert!(md.contains("Vernier: FAIL"));
    assert!(md.contains("tokens_per_trace"));
    assert!(md.contains("looping trace"));

    // Offline diff of the saved candidate gives the same verdict.
    let diff = vernier(&dir, &["diff", "base.parquet", "cand.parquet"]);
    assert_eq!(diff.status.code(), Some(1));
    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn child_exit_code_is_propagated_and_empty_runs_warn() {
    let Some(py) = python() else { return };
    let dir = tmpdir("exit");
    let out = vernier(
        &dir,
        &[
            "record",
            "--out",
            "r.parquet",
            "--",
            py,
            "-c",
            "import sys; sys.exit(3)",
        ],
    );
    assert_eq!(out.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&out.stderr).contains("no spans received"));
    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn init_writes_a_config_that_gate_accepts() {
    let dir = tmpdir("init");
    assert!(vernier(&dir, &["init"]).status.success());
    assert!(
        !vernier(&dir, &["init"]).status.success(),
        "refuses to overwrite"
    );
    let text = std::fs::read_to_string(dir.join("vernier.toml")).unwrap();
    vernier::config::Config::parse(&text).unwrap();
    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn bad_baseline_is_an_error_not_a_regression() {
    let dir = tmpdir("bad");
    std::fs::write(dir.join("junk.parquet"), b"not parquet").unwrap();
    let out = vernier(&dir, &["diff", "junk.parquet", "junk.parquet"]);
    assert_eq!(out.status.code(), Some(2));
    std::fs::remove_dir_all(dir).ok();
}
