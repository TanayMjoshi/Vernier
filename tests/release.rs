//! Release bookkeeping. The version in `Cargo.toml` is the single source of
//! truth; these tests fail when the binary or the docs disagree with it.
//!
//! `env!("CARGO_PKG_VERSION")` is filled in by Cargo at compile time from
//! `Cargo.toml`. So bumping the version there without also updating the
//! README, the install script, the action and the changelog fails `cargo
//! test`, which is the reminder to update them.

use std::path::Path;
use std::process::Command;

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Every place that shows users a version to copy: (file, text right before
/// the version number).
const MENTIONS: [(&str, &str); 4] = [
    ("README.md", "VERNIER_VERSION=v"),
    ("README.md", "TanayMjoshi/Vernier@v"),
    ("install.sh", "release tag to install, e.g. v"),
    ("action.yml", "Vernier release to install, e.g. v"),
];

fn repo_file(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(name);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("reading {}: {e}", path.display()))
}

#[test]
fn binary_reports_the_cargo_version() {
    let out = Command::new(env!("CARGO_BIN_EXE_vernier"))
        .arg("--version")
        .output()
        .expect("run vernier --version");
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        format!("vernier {VERSION}")
    );
}

#[test]
fn docs_show_the_current_version() {
    for (file, prefix) in MENTIONS {
        let text = repo_file(file);
        let all = text.matches(prefix).count();
        let current = text.matches(&format!("{prefix}{VERSION}")).count();
        assert!(all > 0, "{file}: expected to find `{prefix}<version>`");
        assert_eq!(
            current, all,
            "{file}: every `{prefix}<version>` should say {VERSION}"
        );
    }

    // The README status line only names major.minor, e.g. "Status: v0.2".
    let status = format!(
        "Status: v{}.{},",
        env!("CARGO_PKG_VERSION_MAJOR"),
        env!("CARGO_PKG_VERSION_MINOR")
    );
    assert!(
        repo_file("README.md").contains(&status),
        "README.md should contain `{status}`"
    );
}

#[test]
fn changelog_starts_with_the_current_version() {
    let changelog = repo_file("CHANGELOG.md");
    // The first "## [x.y.z]" heading is the newest release.
    let newest = changelog
        .lines()
        .find(|line| line.starts_with("## ["))
        .expect("CHANGELOG.md has no `## [version]` heading");
    assert!(
        newest.starts_with(&format!("## [{VERSION}]")),
        "CHANGELOG.md's newest entry is `{newest}`, expected version {VERSION}"
    );
}
