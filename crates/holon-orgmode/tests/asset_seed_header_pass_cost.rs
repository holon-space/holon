//! The cost of the asset seed's `#+ID` pass on a large synthetic vault.
//!
//! The seed reads every org file's header (up to its first headline) before the
//! initial sync may start, so its time is a delay on the first projection.
//! Run with `cargo test -p holon-orgmode --features di --test main
//! asset_seed_header_pass_cost -- --ignored --nocapture`.

#![cfg(feature = "di")]

use std::time::Duration;
use std::time::Instant;

use holon_filesystem::RealFileSystem;
use holon_orgmode::di::OrgModeConfig;
use holon_orgmode::di::seed_default_org_assets;

const ASSET: &str = "#+TITLE: Journals\n#+ID: journals\n";

fn page(n: usize, declares_asset: bool) -> String {
    let id = if declares_asset {
        "journals".to_string()
    } else {
        format!("page-{n}")
    };
    let mut text = format!("#+TITLE: Page {n}\n#+ID: {id}\n\n");
    for h in 0..20 {
        text.push_str(&format!(
            "* Heading {h}\n:PROPERTIES:\n:ID: b-{n}-{h}\n:END:\n"
        ));
        text.push_str(&"Body text of a block in a synthetic page. ".repeat(4));
        text.push('\n');
    }
    text
}

fn vault(files: usize, with_declarer: bool) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for n in 0..files {
        std::fs::write(
            dir.path().join(format!("p{n}.org")),
            page(n, with_declarer && n == files / 2),
        )
        .unwrap();
    }
    dir
}

async fn seed(dir: &tempfile::TempDir) -> Duration {
    let mut config = OrgModeConfig::new(dir.path().to_path_buf());
    config.seed_assets = vec![("Journals.org".to_string(), ASSET.to_string())];
    let start = Instant::now();
    seed_default_org_assets(&RealFileSystem, &config)
        .await
        .unwrap();
    start.elapsed()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "a measurement; prints the time of the seed per vault size"]
async fn the_time_of_the_header_pass() {
    let profile = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    let sizes = std::env::var("HEADER_PASS_FILES").unwrap_or_else(|_| "1000,5000,20000".into());
    for files in sizes
        .split(',')
        .map(|n| n.parse::<usize>().expect("HEADER_PASS_FILES lists counts"))
    {
        let declared = vault(files, true);
        let mut passes: Vec<Duration> = Vec::new();
        for _ in 0..5 {
            passes.push(seed(&declared).await);
        }
        assert!(
            !declared.path().join("Journals.org").exists(),
            "a vault file declares the asset id, so the seed must not write it"
        );
        passes.sort();
        println!(
            "header-pass profile={profile} files={files} pass_median_ms={} sorted={passes:?}",
            passes[2].as_millis(),
        );

        let undeclared = vault(files, false);
        seed(&undeclared).await;
        assert!(undeclared.path().join("Journals.org").exists());
    }
}
