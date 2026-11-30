//! Every crate tree with its own lockfile (the justfile's `DENY_OWN_LOCKS`)
//! resolves under `--locked`, so a dependency edit to a workspace crate that
//! such a tree builds also refreshes that tree's lockfile.

use std::path::PathBuf;
use std::process::Command;

fn repo_root() -> PathBuf {
    PathBuf::from(
        std::env::var("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR at run time"),
    )
    .parent()
    .and_then(|p| p.parent())
    .expect("repo root above crates/holon-architecture-tests")
    .to_path_buf()
}

/// The manifest dirs the gate's `just deny` checks with `--locked`.
fn own_lock_manifests() -> Vec<String> {
    let justfile = std::fs::read_to_string(repo_root().join("justfile")).expect("read justfile");
    let line = justfile
        .lines()
        .find(|l| l.starts_with("DENY_OWN_LOCKS"))
        .expect("justfile defines DENY_OWN_LOCKS");
    let value = line.split_once(":=").expect("DENY_OWN_LOCKS := \"...\"").1;
    let dirs: Vec<String> = value
        .trim()
        .trim_matches('"')
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    assert!(!dirs.is_empty(), "DENY_OWN_LOCKS names no tree");
    dirs
}

#[test]
fn every_own_lockfile_resolves_under_locked() {
    let root = repo_root();
    let stale: Vec<String> = own_lock_manifests()
        .into_iter()
        .filter_map(|dir| {
            let out = Command::new(env!("CARGO"))
                .args([
                    "metadata",
                    "--locked",
                    "--offline",
                    "--format-version",
                    "1",
                    "--manifest-path",
                ])
                .arg(root.join(&dir).join("Cargo.toml"))
                .current_dir(&root)
                .output()
                .expect("run cargo metadata");
            (!out.status.success())
                .then(|| format!("{dir}: {}", String::from_utf8_lossy(&out.stderr).trim()))
        })
        .collect();
    assert!(
        stale.is_empty(),
        "own lockfiles out of date:\n{}",
        stale.join("\n")
    );
}
