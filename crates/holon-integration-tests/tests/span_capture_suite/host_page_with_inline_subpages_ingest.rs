//! A hand-written page file with `:Page:` headings must be taken in: each such
//! heading moves into its own file and the host file is written without it. If
//! the host file is refused instead, each page stands twice: in its own file
//! and in the host file.
//!
//! @pbt kind harness
//! @pbt covers host-page-inline-subpages-ingest — first ingest of a
//!   hand-authored page inlining `:Page:` children de-inlines them instead of
//!   quarantining the file

#![cfg(feature = "pbt")]

use std::sync::Arc;

use holon_integration_tests::TestEnvironmentBuilder;

use crate::boot_suite::kept_copies::file_sync_notices;
use crate::boot_suite::kept_copies::says_refused;

fn runtime() -> Arc<tokio::runtime::Runtime> {
    Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("rt"),
    )
}

/// The ordinary authoring pattern: write a page, give it subpages inline.
const HOST_ORG: &str = "\
#+ID: hostpage
#+TITLE: Host Page
* Ordinary Note
:PROPERTIES:
:ID: plain-note
:END:
a note that stays in the host file
* Sub One :Page:
:PROPERTIES:
:ID: sub-one
:END:
body of sub one
* Sub Two :Page:
:PROPERTIES:
:ID: sub-two
:END:
body of sub two
* Sub Three :Page:
:PROPERTIES:
:ID: sub-three
:END:
body of sub three
";

/// (heading title, authored `:ID:`) of each inlined child page.
const CHILDREN: [(&str, &str); 3] = [
    ("Sub One", "sub-one"),
    ("Sub Two", "sub-two"),
    ("Sub Three", "sub-three"),
];

#[test]
fn hand_written_page_inlining_page_tagged_children_de_inlines_instead_of_quarantining() {
    let rt = runtime();
    rt.clone().block_on(async {
        let env = TestEnvironmentBuilder::new()
            .with_org_file("Host Page.org", HOST_ORG)
            .build(rt.clone())
            .await
            .expect("boot");
        env.settle().await;

        let refused: Vec<_> = file_sync_notices(&env)
            .into_iter()
            .filter(|notice| says_refused(notice, "Host Page.org"))
            .collect();
        assert!(
            refused.is_empty(),
            "the hand-written host page is not taken in: {refused:#?}"
        );

        use holon_filesystem::FileSystem;
        let scan = FileSystem::scan_directory(env.org_fs.as_ref(), env.org_root())
            .await
            .expect("scan org dir");
        let mut dump = String::new();
        let mut host = String::new();
        let mut homed: Vec<&str> = Vec::new();
        for p in &scan.files {
            let content = FileSystem::read_to_string(env.org_fs.as_ref(), p)
                .await
                .unwrap_or_default();
            dump.push_str(&format!("\n--- {} ---\n{content}", p.display()));
            for (name, id) in CHILDREN {
                if content.contains(&format!("#+ID: {id}")) {
                    homed.push(name);
                }
            }
            if p.file_name().and_then(|s| s.to_str()) == Some("Host Page.org") {
                host = content;
            }
        }

        // Each child page relocated to its own file: the store's de-inline is
        // the intended behavior and is what makes the host's render lossless.
        let missing: Vec<&str> = CHILDREN
            .into_iter()
            .map(|(n, _)| n)
            .filter(|n| !homed.contains(n))
            .collect();
        assert!(
            missing.is_empty(),
            "child page(s) {missing:?} own no identity file — the de-inline never \
             materialized them. Files:{dump}"
        );

        let still_inlined: Vec<&str> = CHILDREN
            .into_iter()
            .map(|(n, _)| n)
            .filter(|name| host.contains(&format!("{name} :Page:")))
            .collect();
        assert!(
            still_inlined.is_empty(),
            "the host file still holds the page(s) {still_inlined:?} that have their own file. \
             Files:{dump}"
        );
    });
}
